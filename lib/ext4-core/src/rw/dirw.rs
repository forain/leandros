//! Directory changes: linear blocks and hashed trees (up to two index levels, as Linux without `large_dir`).
use super::inodew::Raw;
use super::*;
use crate::dir::{index_root, BAD_TREE};
use crate::hash::{name_hash, UNSIGNED};
use crate::inode::*;

const BAD: Error = Error::Corrupt("directory entry");

fn need(name: usize) -> usize { (8 + name).next_multiple_of(4) }

/// Write an entry of `len` bytes at `o`.
fn put_ent(b: &mut [u8], o: usize, len: usize, ino: u32, ft: u8, name: &[u8]) -> Result<()> {
    put32(b, o, ino)?;
    put16(b, o + 4, len as u16)?;
    put(b, o + 6, &[name.len() as u8, ft])?;
    put(b, o + 8, name)
}

/// An index block: the entries (hash, block); the first has hash 0.
struct Index {
    blk: u64,
    b: Vec<u8>,
    off: usize,
    e: Vec<(u32, u32)>,
    limit: usize,
    at: usize,
}
impl Index {
    fn new(blk: u64, b: Vec<u8>, off: usize, tail: usize) -> Result<Index> {
        let (limit, n) = (le16(&b, off)? as usize, le16(&b, off + 2)? as usize);
        if n == 0 || n > limit || limit != (b.len() - off - tail) / 8 {
            return Err(BAD_TREE);
        }
        let mut e = Vec::new();
        e.try_reserve_exact(n + 1).map_err(|_| Error::NoMem)?;
        for i in 0..n {
            e.push((if i == 0 { 0 } else { le32(&b, off + i * 8)? }, le32(&b, off + i * 8 + 4)? & 0x0fff_ffff));
        }
        Ok(Index { blk, b, off, e, limit, at: 0 })
    }
    fn seek(&mut self, h: u32) { self.at = self.e.iter().skip(1).take_while(|x| x.0 <= h).count(); }
    fn fill(&mut self) -> Result<()> {
        put16(&mut self.b, self.off, self.limit as u16)?;
        put16(&mut self.b, self.off + 2, self.e.len() as u16)?;
        for (i, (h, c)) in self.e.iter().enumerate() {
            if i > 0 {
                put32(&mut self.b, self.off + i * 8, *h)?;
            }
            put32(&mut self.b, self.off + i * 8 + 4, *c)?;
        }
        Ok(())
    }
}

impl<D: BlockDevMut> RwFs<D> {
    /// End of the entries of a block without an index.
    fn ents_end(&self) -> usize { self.bs() - if self.csum() { 12 } else { 0 } }

    fn blank(&self) -> Result<Vec<u8>> {
        let mut b = zeroed(self.bs())?;
        let end = self.ents_end();
        put16(&mut b, 4, end as u16)?;
        Ok(b)
    }

    /// Store block `l` of a directory with its checksum. `index`: where the index entries start, if it has them.
    fn put_dir(&mut self, r: &Raw, l: u64, mut b: Vec<u8>, index: Option<usize>) -> Result<()> {
        let dir = self.parse(r)?;
        let Kind::Data(p) = self.fs.map(&dir, l, 1)?.kind else { return Err(Error::Corrupt("hole in a directory")) };
        self.zone_free(p, 1)?;
        if self.csum() {
            if let Some(off) = index {
                let (limit, n) = (le16(&b, off)? as usize, le16(&b, off + 2)? as usize);
                let t = off + limit * 8;
                put32(&mut b, t, 0)?;
                let c = crc32c(crc32c(dir.csum_seed, sub(&b, 0, off + n * 8)?), &[0; 8]);
                put32(&mut b, t + 4, c)?;
            } else {
                let t = b.len() - 12;
                put(&mut b, t, &[0, 0, 0, 0, 12, 0, 0, 0xDE])?;
                let c = crc32c(dir.csum_seed, sub(&b, 0, t)?);
                put32(&mut b, t + 8, c)?;
            }
        }
        self.put(p, b)
    }

    /// A new block at the end of the directory; it must be stored in the same operation.
    fn grow_dir(&mut self, r: &mut Raw) -> Result<u64> {
        let l = r.size()? >> self.fs.sb.block_bits;
        if l >= 1 << 21 {
            return Err(Error::NoSpace); // 2 GiB, the limit without `large_dir`
        }
        if r.flags()? & FL_EXTENTS == 0 {
            return Err(Error::Unsupported("a directory with a block map cannot grow"));
        }
        let goal = self.goal(r, l)?;
        let (p, _) = self.alloc_blocks(goal, 1)?;
        self.ext_insert(r, ext::Ent { l: l as u32, len: 1, p, un: false })?;
        r.add_blocks(&self.fs.sb, 1)?;
        r.set_size((l + 1) << self.fs.sb.block_bits)?;
        Ok(l)
    }

    /// The first block of a new directory. The caller stores `r`.
    pub(super) fn dir_init(&mut self, r: &mut Raw, parent: u32) -> Result<()> {
        let l = self.grow_dir(r)?;
        let mut b = zeroed(self.bs())?;
        let end = self.ents_end();
        put_ent(&mut b, 0, 12, r.ino, 2, b".")?;
        put_ent(&mut b, 12, end - 12, parent, 2, b"..")?;
        self.put_dir(r, l, b, None)
    }

    pub(super) fn dir_empty(&self, dir: &Inode) -> Result<bool> {
        let mut empty = true;
        self.fs.readdir(dir, 0, &mut |n, _, _, _| {
            empty = matches!(n, b"." | b"..");
            empty
        })?;
        Ok(empty)
    }

    /// Put the entry into the free room of `b`, if there is enough.
    fn place(&self, b: &mut [u8], name: &[u8], ino: u32, ft: u8) -> Result<bool> {
        let want = need(name.len());
        let end = self.ents_end();
        let mut o = 0;
        while o < end {
            let mut it = self.fs.ents(b);
            it.pos = o;
            let (next, i, _, n) = it.next().ok_or(BAD)??;
            if next > end {
                return Err(BAD);
            }
            let used = if i == 0 { 0 } else { need(n.len()) };
            if next - o >= used + want {
                if used != 0 {
                    put16(b, o + 4, used as u16)?;
                }
                put_ent(b, o + used, next - o - used, ino, ft, name)?;
                return Ok(true);
            }
            o = next;
        }
        Ok(false)
    }

    /// Add a name that is not there yet. The caller stores `r`.
    pub(super) fn dir_add(&mut self, r: &mut Raw, name: &[u8], ino: u32, ft: u8) -> Result<()> {
        if name.is_empty() || name.contains(&0) || name.contains(&b'/') {
            return Err(Error::Invalid);
        }
        if name.len() > 255 {
            return Err(Error::NameTooLong);
        }
        let dir = self.parse(r)?;
        self.fs.dir_ok(&dir)?;
        if dir.has(FL_INDEX) {
            return self.add_hashed(r, &dir, name, ino, ft);
        }
        let n = dir.size >> self.fs.sb.block_bits;
        for l in 0..n {
            let (mut b, _) = self.fs.dir_block(&dir, l)?;
            if self.place(&mut b, name, ino, ft)? {
                return self.put_dir(r, l, b, None);
            }
        }
        if n == 1 && self.fs.sb.compat & COMPAT_DIR_INDEX != 0 && self.make_index(r, &dir)? {
            let dir = self.parse(r)?;
            return self.add_hashed(r, &dir, name, ino, ft);
        }
        let l = self.grow_dir(r)?;
        let mut b = self.blank()?;
        if !self.place(&mut b, name, ino, ft)? {
            return Err(BAD);
        }
        self.put_dir(r, l, b, None)
    }

    fn index_tail(&self) -> usize { if self.csum() { 8 } else { 0 } }

    /// Turn a directory of one full block into a tree with one leaf. False: this one cannot be.
    fn make_index(&mut self, r: &mut Raw, dir: &Inode) -> Result<bool> {
        let mut sb = [0u8; SB_SIZE];
        self.fs.read_bytes(SB_OFFSET, &mut sb)?;
        let version = u8_at(&sb, 0xFC)?;
        if version > 2 || r.flags()? & FL_EXTENTS == 0 {
            return Ok(false);
        }
        let (old, _) = self.fs.dir_block(dir, 0)?;
        let mut leaf = self.blank()?;
        let mut parent = 0;
        for (i, e) in self.fs.ents(&old).enumerate() {
            let (_, ino, ft, name) = e?;
            match i {
                0 if name != b"." => return Ok(false),
                0 => {}
                1 if name != b".." => return Ok(false),
                1 => parent = ino,
                _ if ino == 0 => {}
                _ => {
                    if !self.place(&mut leaf, name, ino, ft)? {
                        return Err(BAD);
                    }
                }
            }
        }
        r.set_flags(r.flags()? | FL_INDEX)?;
        let l = self.grow_dir(r)?;
        self.put_dir(r, l, leaf, None)?;
        let bs = self.bs();
        let mut b = zeroed(bs)?;
        put_ent(&mut b, 0, 12, r.ino, 2, b".")?;
        put_ent(&mut b, 12, bs - 12, parent, 2, b"..")?;
        put(&mut b, 28, &[version, 8, 0, 0])?;
        let off = 32;
        put16(&mut b, off, ((bs - off - self.index_tail()) / 8) as u16)?;
        put16(&mut b, off + 2, 1)?;
        put32(&mut b, off + 4, l as u32)?;
        self.put_dir(r, 0, b, Some(off))?;
        Ok(true)
    }

    fn store_index(&mut self, r: &Raw, mut x: Index) -> Result<()> {
        x.fill()?;
        self.put_dir(r, x.blk, x.b, Some(x.off))
    }

    fn add_hashed(&mut self, r: &mut Raw, dir: &Inode, name: &[u8], ino: u32, ft: u8) -> Result<()> {
        let (b, _) = self.fs.dir_block(dir, 0)?;
        let (off, mut version, levels) = index_root(&b)?;
        if version < UNSIGNED && self.fs.sb.hash_unsigned {
            version += UNSIGNED;
        }
        let seed = self.fs.sb.hash_seed;
        let hash = |n: &[u8]| name_hash(n, version, &seed).ok_or(Error::Unsupported("directory hash"));
        if levels > 1 {
            return Err(BAD_TREE);
        }
        let h = hash(name)?;
        let tail = self.index_tail();
        let mut path = Vec::new();
        push(&mut path, Index::new(0, b, off, tail)?)?;
        path[0].seek(h);
        if levels == 1 {
            let blk = path[0].e.get(path[0].at).ok_or(BAD_TREE)?.1 as u64;
            let (b, index) = self.fs.dir_block(dir, blk)?;
            if !index || blk == 0 {
                return Err(BAD_TREE);
            }
            let mut x = Index::new(blk, b, 8, tail)?;
            x.seek(h);
            push(&mut path, x)?;
        }
        let last = path.last().ok_or(BAD_TREE)?;
        let leaf = last.e.get(last.at).ok_or(BAD_TREE)?.1 as u64;
        let (mut b, index) = self.fs.dir_block(dir, leaf)?;
        // without checksums a leaf that lost all its names looks like an index block
        if index && self.csum() {
            return Err(BAD_TREE);
        }
        if self.place(&mut b, name, ino, ft)? {
            return self.put_dir(r, leaf, b, None);
        }

        // Split the leaf in the middle of its hashes.
        let mut all: Vec<(u32, u32, u8, &[u8])> = Vec::new();
        for e in self.fs.ents(&b) {
            let (_, i, t, n) = e?;
            if i != 0 {
                push(&mut all, (hash(n)?, i, t, n))?;
            }
        }
        if all.is_empty() {
            // nothing but unused entries, each too short: they become one
            let mut b = self.blank()?;
            return if self.place(&mut b, name, ino, ft)? { self.put_dir(r, leaf, b, None) } else { Err(BAD) };
        }
        push(&mut all, (h, ino, ft, name))?;
        all.sort_unstable_by_key(|x| (x.0, x.3));
        let total: usize = all.iter().map(|x| need(x.3.len())).sum();
        let (mut half, mut sum) = (0, 0);
        while half < all.len() - 1 && (half == 0 || sum + need(all[half].3.len()) <= total / 2) {
            sum += need(all[half].3.len());
            half += 1;
        }
        let split = all.get(half).ok_or(BAD)?.0;
        // bit 0 says that names of this hash are in the leaf before as well
        let mark = split | half.checked_sub(1).and_then(|i| all.get(i)).is_some_and(|x| x.0 == split) as u32;
        let mut parts = [self.blank()?, self.blank()?];
        for (i, (_, ino, t, n)) in all.iter().enumerate() {
            if !self.place(&mut parts[(i >= half) as usize], n, *ino, *t)? {
                return Err(Error::NoSpace);
            }
        }
        let [low, high] = parts;
        let nl = self.grow_dir(r)?;
        self.put_dir(r, leaf, low, None)?;
        self.put_dir(r, nl, high, None)?;
        self.index_add(r, path, (mark, nl as u32))
    }

    /// Put a new child behind the one the path goes through.
    fn index_add(&mut self, r: &mut Raw, mut path: Vec<Index>, child: (u32, u32)) -> Result<()> {
        let mut x = path.pop().ok_or(BAD_TREE)?;
        x.e.insert(x.at + 1, child);
        if x.e.len() <= x.limit {
            return self.store_index(r, x);
        }
        let bs = self.bs();
        let limit = (bs - 8 - self.index_tail()) / 8;
        let node = |blk: u64, e: Vec<(u32, u32)>| -> Result<Index> {
            let mut b = zeroed(bs)?;
            put16(&mut b, 4, bs as u16)?;
            Ok(Index { blk, b, off: 8, e, limit, at: 0 })
        };
        match path.pop() {
            None => {
                // the root is full: its entries move one level down
                let nb = self.grow_dir(r)?;
                let e = core::mem::take(&mut x.e);
                x.e.push((0, nb as u32));
                put(&mut x.b, 24 + 6, &[1])?;
                self.store_index(r, node(nb, e)?)?;
                self.store_index(r, x)
            }
            Some(mut root) => {
                if root.e.len() >= root.limit {
                    return Err(Error::NoSpace); // Linux: "directory index full"
                }
                let mut high = x.e.split_off(x.e.len() / 2);
                let first = high.first_mut().ok_or(BAD_TREE)?;
                let h = core::mem::replace(&mut first.0, 0);
                let nb = self.grow_dir(r)?;
                self.store_index(r, node(nb, high)?)?;
                self.store_index(r, x)?;
                root.e.insert(root.at + 1, (h, nb as u32));
                self.store_index(r, root)
            }
        }
    }

    /// (position of the entry before it, its own position, its end) of `name` in block `b`.
    fn find_ent(&self, b: &[u8], name: &[u8]) -> Result<(Option<usize>, usize, usize)> {
        let (mut o, mut prev) = (0, None);
        for e in self.fs.ents(b) {
            let (end, ino, _, n) = e?;
            if ino != 0 && n == name {
                return Ok((prev, o, end));
            }
            (prev, o) = (Some(o), end);
        }
        Err(Error::NotFound)
    }

    /// Block of the directory with `name`, its number, and where the index entries start if it is an index block.
    fn block_of(&self, dir: &Inode, name: &[u8]) -> Result<(u64, Vec<u8>, Option<usize>)> {
        let l = if name == b".." { 0 } else { self.fs.locate(dir, name)?.1 };
        let (b, index) = self.fs.dir_block(dir, l)?;
        let off = if index { Some(index_root(&b)?.0) } else { None };
        Ok((l, b, off))
    }

    pub(super) fn dir_remove(&mut self, r: &Raw, name: &[u8]) -> Result<()> {
        let dir = self.parse(r)?;
        let (l, mut b, index) = self.block_of(&dir, name)?;
        let (prev, o, end) = self.find_ent(&b, name)?;
        if index.is_some() {
            return Err(BAD);
        }
        match prev {
            Some(p) => {
                put16(&mut b, p + 4, (end - p) as u16)?;
                wr(&mut b, o, end - o)?.fill(0);
            }
            None => put32(&mut b, o, 0)?,
        }
        self.put_dir(r, l, b, None)
    }

    /// Let the existing `name` (also "..") lead to another inode.
    pub(super) fn dir_set(&mut self, r: &Raw, name: &[u8], ino: u32, ft: u8) -> Result<()> {
        let dir = self.parse(r)?;
        let (l, mut b, index) = self.block_of(&dir, name)?;
        let (_, o, _) = self.find_ent(&b, name)?;
        put32(&mut b, o, ino)?;
        put(&mut b, o + 7, &[ft])?;
        self.put_dir(r, l, b, index)
    }
}
