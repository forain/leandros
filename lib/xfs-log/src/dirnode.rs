//! Directories in the node form: data blocks, a da btree of LEAFN blocks (`da.rs`) at the leaf offset and
//! free-index blocks (the largest free region of every data block) at the free offset.
//!
//! Unlike the smaller forms a node directory is not read as a whole: an operation reads the blocks on its way (tree path,
//! one data block, the free index) and edits copies of them, so its work and its memory do not grow with the
//! directory. `dir_store` writes the copies back.
//!
//! Written from the book ("Node Directories") and `xfs_db` dumps; no Linux/xfsprogs source.
use crate::da::*;
use crate::dir::DEnt;
use crate::*;
use alloc::vec::Vec;
use core::marker::PhantomData;
use xfs_core::crc::update_cksum;
use xfs_core::dir::*;
use xfs_core::util::*;

const HDR: usize = DIR3_DATA_HDR_SIZE;
const FREETAG: u16 = 0xffff;
/// "This data block does not exist" in the free index.
const NOBLK: u16 = 0xffff;
/// Free-index block: number of the first data block it lists, entries in use, entries that name a block.
const F_FIRST: usize = 48;
const F_VALID: usize = 52;
const F_USED: usize = 56;
const F_BESTS: usize = DIR3_FREE_HDR_SIZE;

#[derive(Clone, Debug)]
pub(crate) struct NodeDir {
    pub bl: Blocks,
    leafdb: u64,
    freedb: u64,
    brk: u32,
}

/// Where a name was found.
struct Hit {
    path: Path,
    /// Entry of the leaf at the end of `path`.
    idx: usize,
    db: u64,
    off: usize,
    ent: DEnt,
}

/// Entry or free region at `p` of data block `b`: (length, is free).
fn item(b: &[u8], p: usize) -> Result<(usize, bool)> {
    let bad = LogError::Corrupt("dir: data block");
    if be16(b, p) == FREETAG {
        let l = be16(b, p + 2) as usize;
        if l < 8 || l % 8 != 0 || p + l > b.len() {
            return Err(bad);
        }
        return Ok((l, true));
    }
    // the last 8 bytes of a block can only be free space
    let nl = if p + 16 <= b.len() { b[p + 8] as usize } else { 0 };
    let l = data_entsize(nl, true);
    if nl == 0 || p + l > b.len() || be16(b, p + l - 2) as usize != p {
        return Err(bad);
    }
    Ok((l, false))
}

fn put_free(b: &mut [u8], p: usize, l: usize) {
    b[p..p + 2].copy_from_slice(&FREETAG.to_be_bytes());
    b[p + 2..p + 4].copy_from_slice(&(l as u16).to_be_bytes());
    b[p + l - 2..p + l].copy_from_slice(&(p as u16).to_be_bytes());
}

/// Merge neighbouring free regions and set the table of the three largest. Returns the largest length.
fn refree(b: &mut [u8]) -> Result<u16> {
    let end = b.len();
    let mut top = [(0usize, 0usize); 3];
    let (mut p, mut run) = (HDR, None::<usize>);
    loop {
        let it = if p < end { Some(item(b, p)?) } else { None };
        if let Some((l, true)) = it {
            run.get_or_insert(p);
            p += l;
            continue;
        }
        if let Some(s) = run.take() {
            put_free(b, s, p - s);
            // longest first, the lower offset among equals
            let mut x = (p - s, s);
            for t in top.iter_mut() {
                if x.0 > t.0 {
                    core::mem::swap(t, &mut x);
                }
            }
        }
        match it {
            Some((l, _)) => p += l,
            None => break,
        }
    }
    for (i, (l, o)) in top.iter().enumerate() {
        b[48 + 4 * i..50 + 4 * i].copy_from_slice(&(*o as u16).to_be_bytes());
        b[50 + 4 * i..52 + 4 * i].copy_from_slice(&(*l as u16).to_be_bytes());
    }
    Ok(top[0].0 as u16)
}

fn put_entry(b: &mut [u8], off: usize, e: &DEnt) {
    let es = data_entsize(e.name.len(), true);
    b[off..off + es].fill(0);
    b[off..off + 8].copy_from_slice(&e.ino.to_be_bytes());
    b[off + 8] = e.name.len() as u8;
    b[off + 9..off + 9 + e.name.len()].copy_from_slice(&e.name);
    b[off + 9 + e.name.len()] = e.ftype;
    b[off + es - 2..off + es].copy_from_slice(&(off as u16).to_be_bytes());
}

impl NodeDir {
    /// The directory `owner` whose blocks the volume maps as `map`.
    pub fn new(owner: u64, bs: usize, map: Vec<Ext>, brk: u32) -> NodeDir {
        NodeDir { bl: Blocks::new(owner, bs, map), leafdb: DIR2_LEAF_OFFSET / bs as u64, freedb: DIR2_FREE_OFFSET / bs as u64, brk }
    }

    pub fn try_clone(&self) -> Result<NodeDir> {
        Ok(NodeDir { bl: self.bl.try_clone()?, leafdb: self.leafdb, freedb: self.freedb, brk: self.brk })
    }

    /// The node form of a directory whose leaf table no longer fits one block: the data blocks as `data` (by number,
    /// None: a hole), the sorted (hash, address / 8) of every entry, the largest free length of every data block.
    pub fn convert(owner: u64, bs: usize, data: Vec<Option<Vec<u8>>>, ents: &[(u32, u32)], bests: &[u16], brk: u32) -> Result<NodeDir> {
        let mut n = NodeDir { bl: Blocks::whole(owner, bs), leafdb: DIR2_LEAF_OFFSET / bs as u64, freedb: DIR2_FREE_OFFSET / bs as u64, brk };
        for (db, b) in data.into_iter().enumerate() {
            if let Some(b) = b {
                n.bl.create(db as u64, b)?;
            }
        }
        // the leaf table was full with one entry more than it could take together with the free table, so it fits a
        // leaf block without that table
        if ents.len() > max_ents(bs) {
            return Err(LogError::Unsupported("dir2 node form"));
        }
        let mut l = try_zeroed(bs)?;
        l[8..10].copy_from_slice(&DIR3_LEAFN_MAGIC.to_be_bytes());
        for (i, e) in ents.iter().enumerate() {
            set_ent(&mut l, i, *e);
        }
        set_cnt(&mut l, ents.len());
        n.bl.create(n.leafdb, l)?;
        for (i, c) in bests.chunks(n.maxbests()).enumerate() {
            let mut f = n.new_free(i as u64)?;
            f[F_VALID..F_VALID + 4].copy_from_slice(&(c.len() as u32).to_be_bytes());
            f[F_USED..F_USED + 4].copy_from_slice(&(c.iter().filter(|b| **b != NOBLK).count() as u32).to_be_bytes());
            for (k, b) in c.iter().enumerate() {
                f[F_BESTS + 2 * k..F_BESTS + 2 * k + 2].copy_from_slice(&b.to_be_bytes());
            }
            n.bl.create(n.freedb + i as u64, f)?;
        }
        Ok(n)
    }

    fn da(&self) -> Da<LeafN> {
        Da { root: self.leafdb, end: self.freedb, brk: self.brk, t: PhantomData }
    }
    fn maxbests(&self) -> usize {
        (self.bl.bs - F_BESTS) / 2
    }
    fn new_free(&self, fb: u64) -> Result<Vec<u8>> {
        let mut f = try_zeroed(self.bl.bs)?;
        f[0..4].copy_from_slice(&DIR3_FREE_MAGIC.to_be_bytes());
        f[F_FIRST..F_FIRST + 4].copy_from_slice(&((fb * self.maxbests() as u64) as u32).to_be_bytes());
        Ok(f)
    }

    /// Data blocks up to the last one (the directory's size in blocks).
    pub fn data_len(&self) -> u64 {
        self.bl.last_below(self.leafdb).map_or(0, |b| b + 1)
    }

    fn data_block<'a, S: Src>(&'a self, xl: &S, db: u64) -> Result<alloc::borrow::Cow<'a, [u8]>> {
        let b = self.bl.peek(xl, db)?;
        if be32(&b, 0) != DIR3_DATA_MAGIC {
            return Err(LogError::Corrupt("dir: data block magic"));
        }
        Ok(b)
    }

    fn find<S: Src>(&self, xl: &S, name: &[u8]) -> Result<Option<Hit>> {
        let h = hashname(name);
        let da = self.da();
        let mut path = da.descend(xl, &self.bl, h)?;
        loop {
            let leaf = self.bl.peek(xl, path.leaf)?;
            for idx in lower(&leaf, h)..cnt(&leaf) {
                let (eh, a) = ent(&leaf, idx);
                if eh != h {
                    return Ok(None);
                }
                if a == 0 {
                    continue;
                }
                let at = a as u64 * 8;
                let (db, off) = (at / self.bl.bs as u64, (at % self.bl.bs as u64) as usize);
                if db >= self.leafdb || off < HDR {
                    return Err(LogError::Corrupt("dir: leaf entry address"));
                }
                let d = self.data_block(xl, db)?;
                if item(&d, off)?.1 {
                    return Err(LogError::Corrupt("dir: leaf entry names free space"));
                }
                let nl = d[off + 8] as usize;
                if &d[off + 9..off + 9 + nl] == name {
                    let ent = DEnt { name: try_bytes(name)?, ino: be64(&d, off), ftype: d[off + 9 + nl] };
                    return Ok(Some(Hit { path, idx, db, off, ent }));
                }
            }
            // a run of equal hashes can go on in the next leaf
            drop(leaf);
            if !da.next(xl, &self.bl, &mut path)? {
                return Ok(None);
            }
        }
    }

    pub fn lookup<S: Src>(&self, xl: &S, name: &[u8]) -> Result<Option<DEnt>> {
        Ok(self.find(xl, name)?.map(|h| h.ent))
    }

    /// Entries, "." and ".." included; stops when `enough` are found.
    pub fn count<S: Src>(&self, xl: &S, enough: usize) -> Result<usize> {
        let da = self.da();
        let mut p = da.first(xl, &self.bl)?;
        let mut n = 0;
        loop {
            n += live(&self.bl.peek(xl, p.leaf)?);
            if n >= enough || !da.next(xl, &self.bl, &mut p)? {
                return Ok(n);
            }
        }
    }

    /// Call `f` for every entry in directory order, "." and ".." included.
    pub fn each<S: Src>(&self, xl: &S, mut f: impl FnMut(&[u8], u64, u8) -> Result<()>) -> Result<()> {
        for db in 0..self.data_len() {
            if !self.bl.mapped(db) {
                continue;
            }
            let b = self.data_block(xl, db)?;
            let mut p = HDR;
            while p < b.len() {
                let (l, free) = item(&b, p)?;
                if !free {
                    let nl = b[p + 8] as usize;
                    f(&b[p + 9..p + 9 + nl], be64(&b, p), b[p + 9 + nl])?;
                }
                p += l;
            }
        }
        Ok(())
    }

    /// The entries from `from` on, "." and ".." included, out of at most `blocks` data blocks, each with the place behind it, and
    /// where to go on (None: that was the end). A place is an offset in the directory / 8. An entry keeps its place as long as the
    /// directory has this form, so a listing in pieces misses and repeats nothing that stays.
    pub fn scan<S: Src>(&self, xl: &S, from: u64, blocks: usize) -> Result<(Vec<(u64, DEnt)>, Option<u64>)> {
        let per = (self.bl.bs / 8) as u64;
        let (mut v, mut left) = (Vec::new(), blocks);
        for db in from / per..self.data_len() {
            if !self.bl.mapped(db) {
                continue;
            }
            if left == 0 {
                return Ok((v, Some(db * per)));
            }
            left -= 1;
            let b = self.data_block(xl, db)?;
            let mut p = HDR;
            while p < b.len() {
                let (l, free) = item(&b, p)?;
                if !free && db * per + (p / 8) as u64 >= from {
                    let nl = b[p + 8] as usize;
                    let e = DEnt { name: try_bytes(&b[p + 9..p + 9 + nl])?, ino: be64(&b, p), ftype: b[p + 9 + nl] };
                    try_push(&mut v, (db * per + ((p + l) / 8) as u64, e))?;
                }
                p += l;
            }
        }
        Ok((v, None))
    }

    // ---- free index ----

    /// The valid entries of a free-index block, checked.
    fn valid(&self, b: &[u8], fb: u64) -> Result<usize> {
        let n = be32(b, F_VALID) as usize;
        if be32(b, 0) != DIR3_FREE_MAGIC || be32(b, F_FIRST) as u64 != fb * self.maxbests() as u64 || n > self.maxbests() || be32(b, F_USED) as usize > n {
            return Err(LogError::Corrupt("dir: free-index block"));
        }
        Ok(n)
    }

    /// A data block with a free region of at least `es` bytes, or the number a new one gets.
    fn space<S: Src>(&self, xl: &S, es: usize) -> Result<(u64, bool)> {
        let max = self.maxbests() as u64;
        let nfb = self.bl.last_below(u64::MAX).filter(|&o| o >= self.freedb).map_or(0, |o| o - self.freedb + 1);
        let mut hole = None;
        for fb in 0..nfb {
            if !self.bl.mapped(self.freedb + fb) {
                hole.get_or_insert(fb * max);
                continue;
            }
            let b = self.bl.peek(xl, self.freedb + fb)?;
            let n = self.valid(&b, fb)?;
            for i in 0..n {
                match be16(&b, F_BESTS + 2 * i) {
                    NOBLK => _ = hole.get_or_insert(fb * max + i as u64),
                    v if v as usize >= es => return Ok((fb * max + i as u64, true)),
                    _ => {}
                }
            }
            if (n as u64) < max {
                hole.get_or_insert(fb * max + n as u64);
            }
        }
        Ok((hole.unwrap_or(nfb * max), false))
    }

    /// Record the largest free length of data block `db` (NOBLK: the block is gone).
    fn set_best<S: Src>(&mut self, xl: &S, db: u64, v: u16) -> Result<()> {
        if self.brk == 8 {
            return Ok(());
        }
        let max = self.maxbests() as u64;
        let (fb, i) = (db / max, (db % max) as usize);
        let off = self.freedb + fb;
        if !self.bl.mapped(off) {
            if off > u32::MAX as u64 {
                return Err(LogError::NoSpace);
            }
            let f = self.new_free(fb)?;
            self.bl.create(off, f)?;
        }
        let mut n = self.valid(&*self.bl.peek(xl, off)?, fb)?;
        let b = self.bl.edit(xl, off)?;
        let mut used = be32(b, F_USED);
        if i >= n {
            b[F_BESTS + 2 * n..F_BESTS + 2 * (i + 1)].fill(0xff);
            n = i + 1;
        }
        let o = F_BESTS + 2 * i;
        let old = be16(b, o);
        b[o..o + 2].copy_from_slice(&v.to_be_bytes());
        match (old == NOBLK, v == NOBLK) {
            (true, false) => used += 1,
            (false, true) => used = used.saturating_sub(1),
            _ => {}
        }
        while n > 0 && be16(b, F_BESTS + 2 * (n - 1)) == NOBLK {
            n -= 1;
            b[F_BESTS + 2 * n..F_BESTS + 2 * n + 2].fill(0);
        }
        b[F_VALID..F_VALID + 4].copy_from_slice(&(n as u32).to_be_bytes());
        b[F_USED..F_USED + 4].copy_from_slice(&used.to_be_bytes());
        if used == 0 && fb != 0 {
            self.bl.drop_blk(off);
        }
        Ok(())
    }

    // ---- changes (in core; the volume changes in `dir_store`) ----

    /// Add an entry; the caller checked that the name is new.
    pub fn add<S: Src>(&mut self, xl: &S, e: &DEnt) -> Result<()> {
        let bs = self.bl.bs;
        let es = data_entsize(e.name.len(), true);
        let (db, there) = self.space(xl, es)?;
        if db >= self.leafdb {
            return Err(LogError::NoSpace);
        }
        if there {
            self.data_block(xl, db)?;
        } else {
            let mut b = try_zeroed(bs)?;
            b[0..4].copy_from_slice(&DIR3_DATA_MAGIC.to_be_bytes());
            put_free(&mut b, HDR, bs - HDR);
            self.bl.create(db, b)?;
        }
        // the smallest free region that takes it
        let b = self.bl.edit(xl, db)?;
        let (mut p, mut best) = (HDR, None::<(usize, usize)>);
        while p < bs {
            let (l, free) = item(b, p)?;
            if free && l >= es && best.map_or(true, |x| l < x.0) {
                best = Some((l, p));
            }
            p += l;
        }
        let (l, off) = best.ok_or(LogError::Corrupt("dir: the free index promises space the block does not have"))?;
        put_entry(b, off, e);
        if l > es {
            put_free(b, off + es, l - es);
        }
        let best = refree(b)?;
        self.set_best(xl, db, best)?;
        // the leaf entry
        let new = (hashname(&e.name), ((db * bs as u64 + off as u64) >> 3) as u32);
        let da = self.da();
        let path = da.room(xl, &mut self.bl, new.0)?;
        let b = self.bl.edit(xl, path.leaf)?;
        compact(b);
        let mut i = lower(b, new.0);
        while i < cnt(b) && ent(b, i) < new {
            i += 1;
        }
        ins_ent(b, i, new);
        let h = LeafN::last_hash(b);
        da.fix_up(xl, &mut self.bl, &path.nodes, h)
    }

    pub fn remove<S: Src>(&mut self, xl: &S, name: &[u8]) -> Result<DEnt> {
        let Hit { path, idx, db, off, ent } = self.find(xl, name)?.ok_or(LogError::NotFound)?;
        let bs = self.bl.bs;
        let b = self.bl.edit(xl, path.leaf)?;
        del_ent(b, idx);
        compact(b);
        self.da().shrunk(xl, &mut self.bl, &path)?;
        let b = self.bl.edit(xl, db)?;
        let l = item(b, off)?.0;
        put_free(b, off, l);
        let best = refree(b)?;
        if best as usize == bs - HDR && db != 0 {
            self.bl.drop_blk(db);
            self.set_best(xl, db, NOBLK)?;
        } else {
            self.set_best(xl, db, best)?;
        }
        Ok(ent)
    }

    /// Point `name` at another inode; the old one.
    pub fn replace<S: Src>(&mut self, xl: &S, name: &[u8], ino: u64, ftype: u8) -> Result<u64> {
        let h = self.find(xl, name)?.ok_or(LogError::NotFound)?;
        let b = self.bl.edit(xl, h.db)?;
        b[h.off..h.off + 8].copy_from_slice(&ino.to_be_bytes());
        b[h.off + 9 + name.len()] = ftype;
        Ok(h.ent.ino)
    }

    /// Set the inode number of ".." (the second entry of block 0).
    pub fn set_parent<S: Src>(&mut self, xl: &S, parent: u64) -> Result<()> {
        let o = HDR + 16;
        let b = self.bl.edit(xl, 0)?;
        if b[o + 8] != 2 || &b[o + 9..o + 11] != b".." {
            return Err(LogError::Corrupt("dir: dot entries"));
        }
        b[o..o + 8].copy_from_slice(&parent.to_be_bytes());
        Ok(())
    }

    /// The number of data blocks when the directory fits the leaf form again with a quarter of the block to spare (so
    /// that one entry more or less does not convert it back and forth), else None.
    pub fn fits_leaf<S: Src>(&self, xl: &S) -> Result<Option<usize>> {
        let nd = self.data_len();
        let root = self.bl.peek(xl, self.leafdb)?;
        if be16(&root, 8) != DIR3_LEAFN_MAGIC || self.bl.last_below(u64::MAX) != Some(self.freedb) {
            return Ok(None);
        }
        let need = DA_HDR as u64 + 8 * live(&root) as u64 + 2 * nd + 4;
        Ok((need <= self.bl.bs as u64 * 3 / 4).then_some(nd as usize))
    }
}

/// Write the changed blocks of `n` into the caller's transaction: freed blocks cancelled and unmapped, new ones mapped,
/// the inode's size, and of every block only the 128-byte chunks that differ.
pub(crate) fn node_store<D: LogDev>(a: &mut Alloc<D>, d: &mut Dfops, n: &NodeDir) -> Result<()> {
    let sb = a.xl.sb.clone();
    let (ino, bs) = (n.bl.owner, n.bl.bs);
    let bb = (bs / 512) as u32;
    let uuid = sb.block_uuid();
    let tag_of = |off: u64, b: Option<&[u8]>| {
        if off >= n.freedb {
            BLFT_DIR_FREE
        } else if off < n.leafdb {
            BLFT_DIR_DATA
        } else if b.is_some_and(|b| be16(b, 8) == DA3_NODE_MAGIC) {
            BLFT_DA_NODE
        } else {
            BLFT_DIR_LEAFN
        }
    };
    let mut fk = load(a.xl, a.tp, ino)?;
    lock_fork_ags(a, ino, &fk, &[(0, u64::MAX)])?;
    let mut gone: Vec<(u64, u64)> = Vec::new();
    let mut fresh: Vec<u64> = Vec::new();
    for (&off, b) in &n.bl.cur {
        match (b.st, fk.lookup(off)) {
            (St::Gone, Some(e)) => try_push(&mut gone, (off, e.fsb + (off - e.off)))?,
            (St::Live, None) => try_push(&mut fresh, off)?,
            _ => {}
        }
    }
    if n.bl.whole {
        for e in &fk.exts {
            for i in 0..e.len as u64 {
                if !n.bl.cur.contains_key(&(e.off + i)) {
                    try_push(&mut gone, (e.off + i, e.fsb + i))?;
                }
            }
        }
    }
    let changed = !gone.is_empty() || !fresh.is_empty();
    let mut delta = 0i64;
    for (off, fsb) in gone {
        a.xl.buf_inval(a.tp, sb.fsb_daddr(fsb), bb, tag_of(off, None))?;
        delta += unmap_range(a, d, ino, &mut fk, off, 1)?;
    }
    for &off in &fresh {
        delta += alloc_range(a, d, ino, &mut fk, off, 1, false)?;
    }
    if changed {
        store(a, d, ino, &mut fk, delta)?;
    }
    let size = n.data_len() * bs as u64;
    a.xl.inode_mut(a.tp, ino)?[56..64].copy_from_slice(&size.to_be_bytes());
    a.xl.log_inode(a.tp, ino)?;
    for (&off, blk) in n.bl.cur.iter().filter(|(_, b)| b.st == St::Live) {
        let img = &blk.b[..];
        let h = hdr(img).ok_or(LogError::Corrupt("dir: block without a type"))?;
        let e = fk.lookup(off).ok_or(LogError::Corrupt("dir: block not mapped"))?;
        let daddr = sb.fsb_daddr(e.fsb + (off - e.off));
        let tag = tag_of(off, Some(img));
        // a block that changes its type (a root that becomes a node, a leaf table that becomes a tree's leaf) is
        // logged whole, as a new one
        let retyped = fresh.binary_search(&off).is_err() && {
            let b = a.xl.buf_get(a.tp, daddr, bb, tag)?;
            be16(b, 8) != be16(img, 8) && off >= n.leafdb && off < n.freedb || (off < n.leafdb || off >= n.freedb) && be32(b, 0) != be32(img, 0)
        };
        if retyped || fresh.binary_search(&off).is_ok() {
            let b = a.xl.buf_get_new(a.tp, daddr, bb, tag)?;
            b.copy_from_slice(img);
            stamp_id(b, &h, daddr, &uuid, ino);
            a.xl.log_buf(a.tp, daddr, 0, bs)?;
            continue;
        }
        let mut any = false;
        let mut p = DA_HDR;
        loop {
            // the next run of differing chunks (the first chunk begins with the header, compared below)
            let b = a.xl.buf_get(a.tp, daddr, bb, tag)?;
            let same = |b: &[u8], p: usize| {
                let e = (p / BLF_CHUNK + 1) * BLF_CHUNK;
                b[p..e] == img[p..e]
            };
            while p < bs && same(b, p) {
                p = (p / BLF_CHUNK + 1) * BLF_CHUNK;
            }
            if p >= bs {
                break;
            }
            let s = p;
            while p < bs && !same(b, p) {
                p = (p / BLF_CHUNK + 1) * BLF_CHUNK;
            }
            b[s..p].copy_from_slice(&img[s..p]);
            a.xl.log_buf(a.tp, daddr, s, p - s)?;
            any = true;
        }
        let b = a.xl.buf_get(a.tp, daddr, bb, tag)?;
        if any || h.body.iter().any(|&(s, e)| b[s..e] != img[s..e]) {
            for (s, e) in h.body {
                b[s..e].copy_from_slice(&img[s..e]);
            }
            stamp_id(b, &h, daddr, &uuid, ino);
            a.xl.log_buf(a.tp, daddr, 0, DA_HDR)?;
        }
    }
    Ok(())
}

pub(crate) fn stamp_id(b: &mut [u8], h: &Hdr, daddr: u64, uuid: &[u8; 16], ino: u64) {
    b[h.blkno..h.blkno + 8].copy_from_slice(&daddr.to_be_bytes());
    b[h.uuid..h.uuid + 16].copy_from_slice(uuid);
    b[h.owner..h.owner + 8].copy_from_slice(&ino.to_be_bytes());
    update_cksum(b, h.crc);
}
