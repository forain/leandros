//! Directory writer (lane xfsdir): dir2 in the short form (in the inode), the single-block form,
//! the leaf form (data blocks plus one leaf1 block with the best-free table) and the node form (a
//! leaf table that no longer fits one block: da btree + free-index blocks, `dirnode.rs`). A
//! directory block larger than one fs block is refused before anything is changed.
//!
//! Written from the book (CC BY-SA, "Directory Structure") and `xfs_db` dumps of Linux-made
//! directories; no Linux/xfsprogs source. The working method is a model: `Dir::load` reads the
//! directory as the buffer cache sees it into entries per data block, the mutators (`add`,
//! `remove`, `replace`, `set_parent`) change the model and choose the form (short form when the
//! entries fit the inode's data fork, block form when they fit one block with its leaf table, leaf
//! form otherwise), and `dir_store` writes the difference back in the caller's transaction (blocks
//! allocated and freed through the bmap layer, freed blocks cancelled, changed blocks logged).
//! Entries keep their offsets inside a data block while the form stays (a removal leaves a free
//! region, an add takes the smallest free region that fits); a change of form re-lays the entries
//! out sequentially. Leaf tables are rebuilt from the entries (no stale entries).
//!
//! The node form is not read as a whole: its queries and changes read the blocks they need, which is why
//! every method takes the log (`Src`). A directory leaves the node form when its entries fit a leaf table
//! with a quarter of the block to spare.
use crate::da::Src;
use crate::dirnode::{node_store, NodeDir};
use crate::*;
use alloc::vec;
use alloc::vec::Vec;
use xfs_core::crc::update_cksum;
use xfs_core::dir::*;
use xfs_core::inode::*;
use xfs_core::util::*;

/// Size of the dir3 data header (hdr 48 + bestfree 3x4 + pad 4) and of "." + ".." in block 0.
const HDR: usize = DIR3_DATA_HDR_SIZE;
const DOT_OFF: usize = HDR;
const DOTDOT_OFF: usize = HDR + 16;
/// First entry offset of block 0 (after "." and ".."), also the first offset of a short form entry.
const FIRST0: usize = HDR + 32;
const FREETAG: u16 = 0xffff;
/// Leaf1 block: da3 info 56 bytes + count/stale/pad 8.
const LEAF_HDR: usize = 64;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DEnt {
    pub name: Vec<u8>,
    pub ino: u64,
    pub ftype: u8,
}

impl DEnt {
    pub fn try_clone(&self) -> Result<DEnt> {
        Ok(DEnt { name: try_bytes(&self.name)?, ino: self.ino, ftype: self.ftype })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Form {
    Sf,
    Block,
    Leaf,
    Node,
}

type Slots = Vec<(usize, DEnt)>;

/// A directory in core.
#[derive(Clone, Debug)]
pub struct Dir {
    pub ino: u64,
    pub form: Form,
    pub parent: u64,
    sf: Vec<(u16, DEnt)>,
    /// Data blocks by directory block number (None = a hole). Entries sorted by offset; "." and ".."
    /// are implicit in block 0.
    data: Vec<Option<Slots>>,
    /// The node form's blocks (`sf` and `data` are empty then).
    node: Option<NodeDir>,
    g: Geo,
    brk: u32,
}

#[derive(Clone, Copy, Debug)]
struct Geo {
    bs: usize,
    leafdb: u64,
    fork_cap: usize,
}

fn entsize(name: &[u8]) -> usize {
    data_entsize(name.len(), true)
}

fn sf_size(ents: &[(u16, DEnt)], parent: u64) -> usize {
    let wide = parent > u32::MAX as u64 || ents.iter().any(|(_, e)| e.ino > u32::MAX as u64);
    let il = if wide { 8 } else { 4 };
    2 + il + ents.iter().map(|(_, e)| 1 + 2 + e.name.len() + 1 + il).sum::<usize>()
}

fn fork_cap(ip: &[u8]) -> usize {
    let fo = ip[82] as usize;
    if fo != 0 { fo * 8 } else { ip.len() - DINODE_CORE_SIZE }
}

/// Names a directory entry may have.
pub fn check_name(name: &[u8]) -> Result<()> {
    if name.is_empty() || name.len() > 255 {
        return Err(LogError::Invalid("name length"));
    }
    if name.iter().any(|&c| c == b'/' || c == 0) || name == b"." || name == b".." {
        return Err(LogError::Invalid("name"));
    }
    Ok(())
}

pub fn ftype_of_mode(mode: u16) -> u8 {
    match mode & S_IFMT {
        S_IFREG => FT_REG_FILE,
        S_IFDIR => FT_DIR,
        S_IFCHR => FT_CHRDEV,
        S_IFBLK => FT_BLKDEV,
        S_IFIFO => FT_FIFO,
        S_IFSOCK => FT_SOCK,
        S_IFLNK => FT_SYMLINK,
        _ => FT_UNKNOWN,
    }
}

fn try_clone_slots<K: Copy>(s: &[(K, DEnt)]) -> Result<Vec<(K, DEnt)>> {
    let mut v = try_with_cap(s.len())?;
    for (k, e) in s {
        v.push((*k, e.try_clone()?));
    }
    Ok(v)
}

impl Dir {
    /// A copy that fails with ENOMEM instead of aborting.
    pub fn try_clone(&self) -> Result<Dir> {
        let mut data = try_with_cap(self.data.len())?;
        for b in &self.data {
            data.push(match b {
                Some(s) => Some(try_clone_slots(s)?),
                None => None,
            });
        }
        let node = match &self.node {
            Some(n) => Some(n.try_clone()?),
            None => None,
        };
        Ok(Dir { ino: self.ino, form: self.form, parent: self.parent, sf: try_clone_slots(&self.sf)?, data, node, g: self.g.clone(), brk: self.brk })
    }

    /// Every entry except "." and "..", in directory order; ENOMEM when the copy does not fit.
    pub fn list<S: Src>(&self, xl: &S) -> Result<Vec<DEnt>> {
        let Some(n) = &self.node else { return self.own_list() };
        let mut v = Vec::new();
        n.each(xl, |name, ino, ftype| {
            if name == b"." || name == b".." {
                return Ok(());
            }
            try_push(&mut v, DEnt { name: try_bytes(name)?, ino, ftype })
        })?;
        Ok(v)
    }

    /// A piece of a directory in the node form (`NodeDir::scan`); None: it has another form.
    pub fn scan<S: Src>(&self, xl: &S, from: u64, blocks: usize) -> Result<Option<(Vec<(u64, DEnt)>, Option<u64>)>> {
        self.node.as_ref().map(|n| n.scan(xl, from, blocks)).transpose()
    }

    /// `list` of the forms below the node form.
    fn own_list(&self) -> Result<Vec<DEnt>> {
        let mut v = try_with_cap(self.own_count())?;
        match self.form {
            Form::Sf => {
                for (_, e) in &self.sf {
                    v.push(e.try_clone()?);
                }
            }
            _ => {
                for s in self.data.iter().flatten() {
                    for (_, e) in s {
                        v.push(e.try_clone()?);
                    }
                }
            }
        }
        Ok(v)
    }

    /// A new empty short-form directory (the inode was just allocated).
    pub fn new_empty<D: LogDev>(xl: &XLog<D>, ino: u64, parent: u64) -> Result<Dir> {
        let ip = xl.inode_view(ino)?;
        Ok(Dir { ino, form: Form::Sf, parent, sf: Vec::new(), data: Vec::new(), node: None, g: geo(xl, &ip)?, brk: xl.dir_break })
    }

    /// Bytes the inode will have for the directory when the change is stored (an attribute can take some first).
    pub(crate) fn set_fork_cap(&mut self, n: usize) {
        self.g.fork_cap = n;
    }

    /// Read directory `ino` as the cache sees it.
    pub fn load<D: LogDev>(xl: &XLog<D>, ino: u64) -> Result<Dir> {
        let ip = xl.inode_view(ino)?;
        if be16(&ip, 2) & S_IFMT != S_IFDIR {
            return Err(LogError::NotDir);
        }
        let g = geo(xl, &ip)?;
        let size = be64(&ip, 56) as usize;
        let mut d = Dir { ino, form: Form::Sf, parent: 0, sf: Vec::new(), data: Vec::new(), node: None, g, brk: xl.dir_break };
        if ip[5] == FMT_LOCAL {
            if size > ip.len() - DINODE_CORE_SIZE {
                return Err(LogError::Corrupt("dir: short form larger than the fork"));
            }
            d.parse_sf(&ip[DINODE_CORE_SIZE..DINODE_CORE_SIZE + size])?;
            return Ok(d);
        }
        if ip[5] != FMT_EXTENTS && ip[5] != FMT_BTREE {
            return Err(LogError::Corrupt("dir: data fork format"));
        }
        let (fk, _) = load_ro(xl, ino)?;
        // only the node form has blocks behind the first leaf block (at least one free-index block)
        if let Some(end) = fk.exts.last().map(|e| e.end()).filter(|&end| end > g.leafdb + 1) {
            // one free-index entry for each block below the leaves
            if end > (DIR2_FREE_OFFSET / g.bs as u64) + g.leafdb.div_ceil((g.bs as u64 - 64) / 2) {
                return Err(LogError::Corrupt("dir: blocks behind the free index"));
            }
            d.parent = dir_parent(xl, ino)?;
            d.form = Form::Node;
            d.node = Some(NodeDir::new(ino, g.bs, fk.exts, xl.dir_break));
            return Ok(d);
        }
        let sb = &xl.sb;
        let mut leaf: Option<Vec<u8>> = None;
        let mut ndata = 0u64;
        // the leaf block has 8 bytes for every entry
        let mut room = (g.bs - LEAF_HDR - 4) / 8;
        let mut block0 = false;
        for e in &fk.exts {
            for i in 0..e.len as u64 {
                let off = e.off + i;
                let daddr = sb.fsb_daddr(e.fsb + i);
                let mut buf = try_zeroed(g.bs)?;
                xl.read_cached(daddr, &mut buf)?;
                if off == g.leafdb {
                    leaf = Some(buf);
                } else {
                    if !xfs_core::crc::verify_cksum(&buf, DIR3_CRC_OFF) || be64(&buf, 8) != daddr || be64(&buf, 40) != ino {
                        return Err(LogError::Corrupt("dir: bad data block header"));
                    }
                    let m = be32(&buf, 0);
                    if m != DIR3_BLOCK_MAGIC && m != DIR3_DATA_MAGIC {
                        return Err(LogError::Corrupt("dir: data block magic"));
                    }
                    block0 |= m == DIR3_BLOCK_MAGIC;
                    if off as usize >= (g.bs - LEAF_HDR - 4) / 2 {
                        // more data blocks than one leaf block can list
                        return Err(LogError::Corrupt("dir: more data blocks than the leaf block can list"));
                    }
                    if d.data.len() <= off as usize {
                        d.data.try_reserve(off as usize + 1 - d.data.len()).map_err(|_| LogError::NoMemory)?;
                        d.data.resize(off as usize + 1, None);
                    }
                    let s = d.parse_data(&buf, off as usize, m == DIR3_BLOCK_MAGIC)?;
                    room = room.checked_sub(s.len()).ok_or(LogError::Corrupt("dir: more entries than the leaf block can list"))?;
                    d.data[off as usize] = Some(s);
                    ndata += 1;
                }
            }
        }
        if ndata == 0 || d.data.first().map_or(true, |b| b.is_none()) {
            return Err(LogError::Corrupt("dir: no first data block"));
        }
        match leaf {
            None => {
                if d.data.len() != 1 || !block0 {
                    return Err(LogError::Corrupt("dir: block form without exactly one block-magic block"));
                }
                d.form = Form::Block;
            }
            Some(l) => {
                if block0 {
                    return Err(LogError::Corrupt("dir: leaf form with a block-magic data block"));
                }
                if be16(&l, 8) != DIR3_LEAF1_MAGIC {
                    return Err(LogError::Corrupt("dir: leaf block magic"));
                }
                if !xfs_core::crc::verify_cksum(&l, DA3_CRC_OFF) || be64(&l, 48) != ino {
                    return Err(LogError::Corrupt("dir: bad leaf block header"));
                }
                d.form = Form::Leaf;
            }
        }
        Ok(d)
    }

    fn parse_sf(&mut self, b: &[u8]) -> Result<()> {
        if b.len() < 6 {
            return Err(LogError::Corrupt("dir: short form too small"));
        }
        let (count, i8) = (b[0] as usize, b[1] as usize);
        let il = if i8 != 0 { 8 } else { 4 };
        let rd = |o: usize| -> Result<u64> {
            if o + il > b.len() {
                return Err(LogError::Corrupt("dir: short form truncated"));
            }
            Ok(if il == 8 { be64(b, o) } else { be32(b, o) as u64 })
        };
        self.parent = rd(2)?;
        let mut p = 2 + il;
        let mut wide = 0;
        for _ in 0..count {
            if p + 3 > b.len() {
                return Err(LogError::Corrupt("dir: short form truncated"));
            }
            let nl = b[p] as usize;
            let off = be16(b, p + 1);
            let name = try_bytes(b.get(p + 3..p + 3 + nl).ok_or(LogError::Corrupt("dir: short form truncated"))?)?;
            let ftype = *b.get(p + 3 + nl).ok_or(LogError::Corrupt("dir: short form truncated"))?;
            let ino = rd(p + 4 + nl)?;
            if ino > u32::MAX as u64 {
                wide += 1;
            }
            p += 4 + nl + il;
            try_push(&mut self.sf, (off, DEnt { name, ino, ftype }))?;
        }
        let _ = wide;
        if p != b.len() {
            return Err(LogError::Corrupt("dir: short form size"));
        }
        Ok(())
    }

    fn parse_data(&mut self, b: &[u8], db: usize, block: bool) -> Result<Slots> {
        let bs = self.g.bs;
        let end = if block {
            let n = be32(b, bs - 8) as usize;
            bs.checked_sub(8 + 8 * n).filter(|&e| e >= FIRST0).ok_or(LogError::Corrupt("dir: block tail"))?
        } else {
            bs
        };
        let mut slots = Vec::new();
        let mut p = if db == 0 { FIRST0 } else { HDR };
        if db == 0 {
            // "." and ".." must be where they belong; ".." carries the parent
            if b[DOT_OFF + 8] != 1 || b[DOT_OFF + 9] != b'.' || b[DOTDOT_OFF + 8] != 2 || &b[DOTDOT_OFF + 9..DOTDOT_OFF + 11] != b".." {
                return Err(LogError::Corrupt("dir: dot entries"));
            }
            self.parent = be64(b, DOTDOT_OFF);
        }
        while p < end {
            if be16(b, p) == FREETAG {
                let l = be16(b, p + 2) as usize;
                if l < 8 || l % 8 != 0 || p + l > end || be16(b, p + l - 2) as usize != p {
                    return Err(LogError::Corrupt("dir: free region"));
                }
                p += l;
                continue;
            }
            // the last 8 bytes of a block can only be free space
            let nl = if p + 16 <= end { b[p + 8] as usize } else { 0 };
            let es = data_entsize(nl, true);
            if nl == 0 || p + es > end || be16(b, p + es - 2) as usize != p {
                return Err(LogError::Corrupt("dir: data entry"));
            }
            let name = try_bytes(&b[p + 9..p + 9 + nl])?;
            try_push(&mut slots, (p, DEnt { name, ino: be64(b, p), ftype: b[p + 9 + nl] }))?;
            p += es;
        }
        if p != end {
            return Err(LogError::Corrupt("dir: data block overrun"));
        }
        Ok(slots)
    }

    /// One line for debugging: form, parent, entry counts per data block.
    pub fn describe(&self) -> alloc::string::String {
        if let Some(n) = &self.node {
            return alloc::format!("Node parent {} data blocks {}", self.parent, n.data_len());
        }
        alloc::format!("{:?} parent {} sf {} blocks {:?}", self.form, self.parent, self.sf.len(), self.data.iter().map(|b| b.as_ref().map(|s| s.len())).collect::<Vec<_>>())
    }

    // ---- queries ----

    /// Entries, "." and ".." not counted.
    pub fn count<S: Src>(&self, xl: &S) -> Result<usize> {
        match &self.node {
            Some(n) => Ok(n.count(xl, usize::MAX)?.saturating_sub(2)),
            None => Ok(self.own_count()),
        }
    }
    fn own_count(&self) -> usize {
        match self.form {
            Form::Sf => self.sf.len(),
            _ => self.data.iter().flatten().map(|s| s.len()).sum(),
        }
    }
    pub fn is_empty<S: Src>(&self, xl: &S) -> Result<bool> {
        match &self.node {
            Some(n) => Ok(n.count(xl, 3)? <= 2),
            None => Ok(self.own_count() == 0),
        }
    }
    pub fn lookup<S: Src>(&self, xl: &S, name: &[u8]) -> Result<Option<DEnt>> {
        match &self.node {
            Some(n) => n.lookup(xl, name),
            None => self.own_lookup(name).map(DEnt::try_clone).transpose(),
        }
    }
    fn own_lookup(&self, name: &[u8]) -> Option<&DEnt> {
        match self.form {
            Form::Sf => self.sf.iter().map(|(_, e)| e).find(|e| e.name == name),
            _ => self.data.iter().flatten().flat_map(|s| s.iter().map(|(_, e)| e)).find(|e| e.name == name),
        }
    }

    // ---- mutators (pure: the disk changes in dir_store) ----

    pub fn add<S: Src>(&mut self, xl: &S, mut e: DEnt) -> Result<()> {
        check_name(&e.name)?;
        if self.brk == 6 {
            e.ftype = 0;
        }
        if self.lookup(xl, &e.name)?.is_some() {
            return Err(LogError::Exists);
        }
        if let Some(n) = &mut self.node {
            return n.add(xl, &e);
        }
        match self.form {
            Form::Sf => {
                // Offsets are those the entries get in the block form; Linux keeps the end of the last
                // entry plus the leaf table and tail inside one block. Past that limit re-lay all
                // offsets sequentially (holes of removed entries are reused that way).
                let end = |sf: &[(u16, DEnt)]| sf.last().map_or(FIRST0, |(o, l)| *o as usize + entsize(&l.name));
                if end(&self.sf) + entsize(&e.name) + (self.sf.len() + 3) * 8 + 8 > self.g.bs {
                    let mut o = FIRST0;
                    for (off, l) in self.sf.iter_mut() {
                        *off = o as u16;
                        o += entsize(&l.name);
                    }
                }
                let off = end(&self.sf);
                if off + entsize(&e.name) > u16::MAX as usize {
                    return Err(LogError::Unsupported("dir2 short form offset"));
                }
                try_push(&mut self.sf, (off as u16, e))?;
            }
            _ => self.place(e)?,
        }
        self.normalize()
    }

    pub fn remove<S: Src>(&mut self, xl: &S, name: &[u8]) -> Result<DEnt> {
        if let Some(n) = &mut self.node {
            let e = n.remove(xl, name)?;
            self.unnode(xl)?;
            return Ok(e);
        }
        let e = match self.form {
            Form::Sf => {
                let i = self.sf.iter().position(|(_, e)| e.name == name).ok_or(LogError::NotFound)?;
                self.sf.remove(i).1
            }
            _ => {
                for s in self.data.iter_mut().flatten() {
                    if let Some(i) = s.iter().position(|(_, e)| e.name == name) {
                        let e = s.remove(i).1;
                        self.normalize()?;
                        return Ok(e);
                    }
                }
                return Err(LogError::NotFound);
            }
        };
        self.normalize()?;
        Ok(e)
    }

    /// Back to the leaf form (or a smaller one) when the entries fit it well.
    fn unnode<S: Src>(&mut self, xl: &S) -> Result<()> {
        let Some(n) = &self.node else { return Ok(()) };
        let Some(nd) = n.fits_leaf(xl)? else { return Ok(()) };
        let Some(n) = self.node.take() else { return Ok(()) };
        let mut data = try_with_cap(nd)?;
        for db in 0..nd {
            data.push(if n.bl.mapped(db as u64) { Some(self.parse_data(&n.bl.peek(xl, db as u64)?, db, false)?) } else { None });
        }
        self.data = data;
        self.form = Form::Leaf;
        self.normalize()
    }

    /// Point the entry `name` at another inode (same size, nothing moves).
    pub fn replace<S: Src>(&mut self, xl: &S, name: &[u8], ino: u64, ftype: u8) -> Result<u64> {
        if let Some(n) = &mut self.node {
            return n.replace(xl, name, ino, ftype);
        }
        let slot = match self.form {
            Form::Sf => self.sf.iter_mut().map(|(_, e)| e).find(|e| e.name == name),
            _ => self.data.iter_mut().flatten().flat_map(|s| s.iter_mut().map(|(_, e)| e)).find(|e| e.name == name),
        };
        let e = slot.ok_or(LogError::NotFound)?;
        let old = e.ino;
        e.ino = ino;
        e.ftype = ftype;
        self.normalize()?;
        Ok(old)
    }

    pub fn set_parent<S: Src>(&mut self, xl: &S, parent: u64) -> Result<()> {
        self.parent = parent;
        if let Some(n) = &mut self.node {
            return n.set_parent(xl, parent);
        }
        self.normalize()
    }

    // ---- layout ----

    /// The entries of data block `db` (none for a block that is not present).
    fn slots(&self, db: usize) -> &[(usize, DEnt)] {
        self.data.get(db).and_then(|s| s.as_deref()).unwrap_or(&[])
    }

    fn gaps(&self, db: usize, limit: usize) -> Vec<(usize, usize)> {
        let mut out = Vec::new();
        let mut cur = if db == 0 { FIRST0 } else { HDR };
        for (o, e) in self.slots(db) {
            if *o > cur {
                out.push((cur, *o - cur));
            }
            cur = *o + entsize(&e.name);
        }
        if limit > cur {
            out.push((cur, limit - cur));
        }
        out
    }

    fn insert_at(&mut self, db: usize, off: usize, e: DEnt) -> Result<()> {
        if self.data.len() <= db {
            self.data.try_reserve(db + 1 - self.data.len()).map_err(|_| LogError::NoMemory)?;
            self.data.resize_with(db + 1, || None);
        }
        let s = self.data[db].get_or_insert_with(Vec::new);
        let i = s.partition_point(|(o, _)| *o < off);
        try_insert(s, i, (off, e))
    }

    fn leaf_count(&self) -> usize {
        self.own_count() + 2
    }

    /// Put an entry into a data block (block form first, then the leaf form's blocks).
    fn place(&mut self, e: DEnt) -> Result<()> {
        let es = entsize(&e.name);
        let bs = self.g.bs;
        if self.form == Form::Block {
            let limit = bs.saturating_sub(8 + 8 * (self.leaf_count() + 1));
            let last_end = self.slots(0).last().map_or(FIRST0, |(o, l)| o + entsize(&l.name));
            if limit >= FIRST0 && last_end <= limit {
                let best = self.gaps(0, limit).into_iter().filter(|g| g.1 >= es).min_by_key(|g| (g.1, g.0));
                if let Some((off, _)) = best {
                    self.insert_at(0, off, e)?;
                    return Ok(());
                }
            }
            self.form = Form::Leaf;
        }
        for db in 0..self.data.len() {
            if self.data[db].is_some() {
                let best = self.gaps(db, bs).into_iter().filter(|g| g.1 >= es).min_by_key(|g| (g.1, g.0));
                if let Some((off, _)) = best {
                    self.insert_at(db, off, e)?;
                    return Ok(());
                }
            }
        }
        let db = self.data.iter().position(|b| b.is_none()).unwrap_or(self.data.len());
        if db as u64 >= self.g.leafdb {
            return Err(LogError::NoSpace);
        }
        if db == self.data.len() {
            try_push(&mut self.data, None)?;
        }
        self.data[db] = Some(Vec::new());
        self.insert_at(db, HDR, e)
    }

    /// All entries in address order, re-laid out sequentially from the first offset of each block.
    fn relayout(&mut self, ents: Vec<DEnt>, limit0: usize) -> Result<Option<()>> {
        let bs = self.g.bs;
        let mut data: Vec<Option<Slots>> = try_with_cap(1)?;
        data.push(Some(Vec::new()));
        let mut cur = FIRST0;
        let mut db = 0;
        for e in ents {
            let es = entsize(&e.name);
            let lim = if db == 0 { limit0 } else { bs };
            if cur + es > lim {
                if limit0 != bs {
                    return Ok(None);
                }
                try_push(&mut data, Some(Vec::new()))?;
                db += 1;
                cur = HDR;
            }
            if let Some(s) = data[db].as_mut() {
                try_push(s, (cur, e))?;
            }
            cur += es;
        }
        self.data = data;
        Ok(Some(()))
    }

    fn all_in_order(&self) -> Result<Vec<DEnt>> {
        self.own_list()
    }

    /// Choose the form for the current entries and fix the layout (see the module comment).
    fn normalize(&mut self) -> Result<()> {
        let bs = self.g.bs;
        let ents = self.all_in_order()?;
        let as_sf: Vec<(u16, DEnt)> = {
            let mut o = FIRST0;
            let mut v = try_with_cap(ents.len())?;
            for e in &ents {
                v.push((o as u16, e.try_clone()?));
                o += entsize(&e.name);
            }
            v
        };
        // Linux converts to the block form as soon as the entries plus leaf table and tail would no longer
        // be a valid block layout (xfs_dir2_sf_verify), even if the fork could still hold them.
        let sf_layout_ok = FIRST0 + ents.iter().map(|e| entsize(&e.name)).sum::<usize>() + (ents.len() + 2) * 8 + 8 <= bs;
        if sf_size(&as_sf, self.parent) <= self.g.fork_cap && sf_layout_ok {
            if self.form != Form::Sf {
                self.sf = as_sf;
                self.data.clear();
                self.form = Form::Sf;
            }
            return Ok(());
        }
        let block_limit = bs.saturating_sub(8 + 8 * (ents.len() + 2));
        match self.form {
            Form::Sf => {
                // to the block form when everything fits one block with its leaf table, else the leaf form
                let mut t = self.try_clone()?;
                let mut e2 = try_with_cap(ents.len())?;
                for e in &ents {
                    e2.push(e.try_clone()?);
                }
                if block_limit >= FIRST0 && t.relayout(e2, block_limit)?.is_some() {
                    self.data = t.data;
                    self.form = Form::Block;
                } else {
                    self.relayout(ents, bs)?.ok_or(LogError::Corrupt("dir: leaf layout"))?;
                    self.form = Form::Leaf;
                }
                self.sf.clear();
            }
            Form::Block => {
                let last_end = self.slots(0).last().map_or(FIRST0, |(o, l)| o + entsize(&l.name));
                if block_limit < FIRST0 || last_end > block_limit {
                    self.form = Form::Leaf;
                }
            }
            Form::Leaf => {
                // free empty data blocks (block 0 is never empty of "." and ".."), trim the end
                for db in 1..self.data.len() {
                    if self.data[db].as_ref().map_or(false, |s| s.is_empty()) {
                        self.data[db] = None;
                    }
                }
                while self.data.last().map_or(false, |b| b.is_none()) {
                    self.data.pop();
                }
                if self.data.len() == 1 {
                    let mut t = self.try_clone()?;
                    if block_limit >= FIRST0 && t.relayout(ents, block_limit)?.is_some() {
                        self.data = t.data;
                        self.form = Form::Block;
                    }
                }
            }
            // (never here: `unnode` leaves the node form first)
            Form::Node => {}
        }
        if self.form == Form::Leaf {
            let need = LEAF_HDR + 8 * self.leaf_count() + 2 * self.data.len() + 4;
            if need > bs {
                self.to_node()?;
            }
        }
        Ok(())
    }

    /// The leaf table no longer fits its block: the same data blocks under a tree and a free index.
    fn to_node(&mut self) -> Result<()> {
        let mut data = try_with_cap(self.data.len())?;
        let mut bests = try_with_cap(self.data.len())?;
        for db in 0..self.data.len() {
            if self.data[db].is_none() {
                data.push(None);
                bests.push(0xffff);
                continue;
            }
            // (the addresses are filled in when the block is stored)
            let (img, best) = self.render_data(db, 0, &[0; 16]);
            data.push(Some(img));
            bests.push(best);
        }
        self.node = Some(NodeDir::convert(self.ino, self.g.bs, data, &self.leaf_entries(), &bests, self.brk)?);
        self.data.clear();
        self.form = Form::Node;
        Ok(())
    }

    // ---- rendering ----

    fn sf_bytes(&self) -> Vec<u8> {
        let wide = self.parent > u32::MAX as u64 || self.sf.iter().any(|(_, e)| e.ino > u32::MAX as u64);
        let put = |v: &mut Vec<u8>, ino: u64| if wide { v.extend_from_slice(&ino.to_be_bytes()) } else { v.extend_from_slice(&(ino as u32).to_be_bytes()) };
        // i8count: the inode numbers above 32 bits, the parent's included (not the entry count)
        let i8 = (self.parent > u32::MAX as u64) as usize + self.sf.iter().filter(|(_, e)| e.ino > u32::MAX as u64).count();
        let mut v = vec![self.sf.len() as u8, if wide { i8 as u8 } else { 0 }];
        put(&mut v, self.parent);
        for (o, e) in &self.sf {
            v.push(e.name.len() as u8);
            v.extend_from_slice(&o.to_be_bytes());
            v.extend_from_slice(&e.name);
            v.push(e.ftype);
            put(&mut v, e.ino);
        }
        v
    }

    /// One data block image (block form: with the leaf table and tail). Also the largest free length.
    fn render_data(&self, db: usize, daddr: u64, uuid: &[u8; 16]) -> (Vec<u8>, u16) {
        let bs = self.g.bs;
        let block = self.form == Form::Block;
        let limit = if block { bs - 8 - 8 * self.leaf_count() } else { bs };
        let mut b = vec![0u8; bs];
        b[0..4].copy_from_slice(&(if block { DIR3_BLOCK_MAGIC } else { DIR3_DATA_MAGIC }).to_be_bytes());
        b[8..16].copy_from_slice(&daddr.to_be_bytes());
        b[24..40].copy_from_slice(uuid);
        b[40..48].copy_from_slice(&self.ino.to_be_bytes());
        let mut free: Vec<(usize, usize)> = Vec::new();
        let mut cur = HDR;
        let put = |b: &mut Vec<u8>, off: usize, ino: u64, name: &[u8], ft: u8| {
            b[off..off + 8].copy_from_slice(&ino.to_be_bytes());
            b[off + 8] = name.len() as u8;
            b[off + 9..off + 9 + name.len()].copy_from_slice(name);
            b[off + 9 + name.len()] = ft;
            let es = data_entsize(name.len(), true);
            b[off + es - 2..off + es].copy_from_slice(&(off as u16).to_be_bytes());
            off + es
        };
        if db == 0 {
            put(&mut b, DOT_OFF, self.ino, b".", FT_DIR);
            cur = put(&mut b, DOTDOT_OFF, self.parent, b"..", FT_DIR);
        }
        for (o, e) in self.slots(db) {
            if *o > cur {
                free.push((cur, *o - cur));
            }
            cur = put(&mut b, *o, e.ino, &e.name, e.ftype);
        }
        if limit > cur {
            free.push((cur, limit - cur));
        }
        for &(o, l) in &free {
            b[o..o + 2].copy_from_slice(&FREETAG.to_be_bytes());
            b[o + 2..o + 4].copy_from_slice(&(l as u16).to_be_bytes());
            b[o + l - 2..o + l].copy_from_slice(&(o as u16).to_be_bytes());
        }
        let mut top = free.clone();
        top.sort_by(|x, y| y.1.cmp(&x.1).then(x.0.cmp(&y.0)));
        for (i, &(o, l)) in top.iter().take(if self.brk == 1 { 0 } else { 3 }).enumerate() {
            b[48 + 4 * i..50 + 4 * i].copy_from_slice(&(o as u16).to_be_bytes());
            b[50 + 4 * i..52 + 4 * i].copy_from_slice(&(l as u16).to_be_bytes());
        }
        if block {
            let ents = self.leaf_entries();
            let tail = bs - 8;
            for (i, (h, a)) in ents.iter().enumerate() {
                let o = limit + 8 * i;
                b[o..o + 4].copy_from_slice(&h.to_be_bytes());
                b[o + 4..o + 8].copy_from_slice(&a.to_be_bytes());
            }
            b[tail..tail + 4].copy_from_slice(&(ents.len() as u32).to_be_bytes());
        }
        update_cksum(&mut b, DIR3_CRC_OFF);
        (b, top.first().map_or(0, |t| t.1 as u16))
    }

    /// (hash, address) of every entry including "." and "..", sorted by hash then address.
    fn leaf_entries(&self) -> Vec<(u32, u32)> {
        let bs = self.g.bs as u64;
        let mut v = vec![(hashname(b"."), (DOT_OFF >> 3) as u32), (hashname(b".."), (DOTDOT_OFF >> 3) as u32)];
        for (db, s) in self.data.iter().enumerate() {
            for (o, e) in s.iter().flatten() {
                v.push((hashname(&e.name), ((db as u64 * bs + *o as u64) >> 3) as u32));
            }
        }
        if self.brk != 2 {
            v.sort();
        }
        v
    }

    fn render_leaf(&self, daddr: u64, uuid: &[u8; 16], bests: &[u16]) -> Vec<u8> {
        let bs = self.g.bs;
        let mut b = vec![0u8; bs];
        b[8..10].copy_from_slice(&DIR3_LEAF1_MAGIC.to_be_bytes());
        b[16..24].copy_from_slice(&daddr.to_be_bytes());
        b[32..48].copy_from_slice(uuid);
        b[48..56].copy_from_slice(&self.ino.to_be_bytes());
        let ents = self.leaf_entries();
        b[56..58].copy_from_slice(&(ents.len() as u16).to_be_bytes());
        for (i, (h, a)) in ents.iter().enumerate() {
            let o = LEAF_HDR + 8 * i;
            b[o..o + 4].copy_from_slice(&h.to_be_bytes());
            b[o + 4..o + 8].copy_from_slice(&a.to_be_bytes());
        }
        b[bs - 4..].copy_from_slice(&(bests.len() as u32).to_be_bytes());
        for (i, v) in bests.iter().enumerate() {
            let o = bs - 4 - 2 * bests.len() + 2 * i;
            b[o..o + 2].copy_from_slice(&v.to_be_bytes());
        }
        update_cksum(&mut b, DA3_CRC_OFF);
        b
    }
}

fn geo<D: LogDev>(xl: &XLog<D>, ip: &[u8]) -> Result<Geo> {
    let sb = &xl.sb;
    if sb.dirblklog != 0 {
        return Err(LogError::Unsupported("directory blocks larger than one fs block"));
    }
    if sb.features_incompat & xfs_core::feature::INCOMPAT_FTYPE == 0 {
        return Err(LogError::Unsupported("directories without file types"));
    }
    if crate::attr::has_parent(xl) && !xl.parent {
        return Err(LogError::Unsupported("parent pointers"));
    }
    let bs = sb.blocksize as usize;
    Ok(Geo { bs, leafdb: DIR2_LEAF_OFFSET / bs as u64, fork_cap: fork_cap(ip) })
}

/// Filesystem block holding file block `off` of the fork.
fn fsb_at(fk: &Fork, off: u64) -> Option<u64> {
    fk.lookup(off).map(|e| e.fsb + (off - e.off))
}

/// Write the change from `old` to `new` (the same directory) into the transaction: blocks mapped
/// and unmapped, freed blocks cancelled, the inode's form/size, the changed blocks logged. The
/// caller sets the times and link counts and calls `finish` on `d`.
pub fn dir_store<D: LogDev>(a: &mut Alloc<D>, d: &mut Dfops, old: &Dir, new: &Dir) -> Result<()> {
    if let Some(n) = &new.node {
        return node_store(a, d, n);
    }
    let sb = a.xl.sb.clone();
    let g = new.g;
    let ino = new.ino;
    let bb = (g.bs / 512) as u32;
    let uuid = sb.block_uuid();
    let want: Vec<u64> = match new.form {
        Form::Sf => vec![],
        Form::Block => vec![0],
        // (a new node form was stored above)
        Form::Leaf | Form::Node => new.data.iter().enumerate().filter(|(_, b)| b.is_some()).map(|(i, _)| i as u64).chain(core::iter::once(g.leafdb)).collect(),
    };
    let mut fk = Fork::default();
    let mut fresh: Vec<u64> = Vec::new();
    let mut changed_map = false;
    let mut delta = 0i64;
    if old.form == Form::Sf && new.form != Form::Sf {
        // local -> extents: an empty extent list before the first block is mapped
        let nr64 = be64(a.xl.inode_view(ino)?.as_slice(), 120) & DIFLAG2_NREXT64 != 0;
        let ip = a.xl.inode_mut(a.tp, ino)?;
        ip[5] = FMT_EXTENTS;
        if nr64 { ip[24..32].fill(0) } else { ip[76..80].fill(0) }
        // only the data fork: the attribute fork behind it stays
        let cap = fork_cap(ip);
        ip[DINODE_CORE_SIZE..DINODE_CORE_SIZE + cap].fill(0);
    }
    if old.form != Form::Sf || new.form != Form::Sf {
        fk = load(a.xl, a.tp, ino)?;
        lock_fork_ags(a, ino, &fk, &[(0, u64::MAX)])?;
        let mut gone = Vec::new();
        for e in &fk.exts {
            for i in 0..e.len as u64 {
                if !want.contains(&(e.off + i)) {
                    gone.push((e.off + i, e.fsb + i));
                }
            }
        }
        for (off, fsb) in gone {
            let tag = if off >= DIR2_FREE_OFFSET / g.bs as u64 { BLFT_DIR_FREE } else if off >= g.leafdb { BLFT_DIR_LEAF1 } else if old.form == Form::Block { BLFT_DIR_BLOCK } else { BLFT_DIR_DATA };
            a.xl.buf_inval(a.tp, sb.fsb_daddr(fsb), bb, tag)?;
            delta += unmap_range(a, d, ino, &mut fk, off, 1)?;
            changed_map = true;
        }
        for &off in &want {
            if fk.lookup(off).is_none() {
                delta += alloc_range(a, d, ino, &mut fk, off, 1, false)?;
                fresh.push(off);
                changed_map = true;
            }
        }
        if changed_map {
            store(a, d, ino, &mut fk, delta)?;
        }
    }
    // the inode: form, size, short-form bytes
    let size = match new.form {
        Form::Sf => new.sf_bytes().len() as u64,
        Form::Block => g.bs as u64,
        Form::Leaf | Form::Node => new.data.len() as u64 * g.bs as u64,
    };
    {
        let sfb = if new.form == Form::Sf { Some(new.sf_bytes()) } else { None };
        let nr64 = be64(a.xl.inode_view(ino)?.as_slice(), 120) & DIFLAG2_NREXT64 != 0;
        let ip = a.xl.inode_mut(a.tp, ino)?;
        if let Some(sfb) = &sfb {
            ip[5] = FMT_LOCAL;
            if nr64 { ip[24..32].fill(0) } else { ip[76..80].fill(0) }
            let cap = fork_cap(ip);
            if sfb.len() > cap {
                return Err(LogError::Corrupt("dir: short form does not fit the fork"));
            }
            ip[DINODE_CORE_SIZE..DINODE_CORE_SIZE + cap].fill(0);
            ip[DINODE_CORE_SIZE..DINODE_CORE_SIZE + sfb.len()].copy_from_slice(sfb);
        }
        ip[56..64].copy_from_slice(&size.to_be_bytes());
    }
    if new.form == Form::Sf {
        a.xl.log_inode_local(a.tp, ino)?;
        return Ok(());
    }
    a.xl.log_inode(a.tp, ino)?;
    // the blocks
    let mut bests: Vec<u16> = Vec::new();
    let mut images: Vec<(u64, Vec<u8>, u16)> = Vec::new();
    for (db, s) in new.data.iter().enumerate() {
        if s.is_none() {
            bests.push(0xffff);
            continue;
        }
        let fsb = fsb_at(&fk, db as u64).ok_or(LogError::Corrupt("dir: data block not mapped"))?;
        let (img, best) = new.render_data(db, sb.fsb_daddr(fsb), &uuid);
        bests.push(best);
        images.push((db as u64, img, if new.form == Form::Block { BLFT_DIR_BLOCK } else { BLFT_DIR_DATA }));
    }
    if new.form == Form::Leaf {
        let fsb = fsb_at(&fk, g.leafdb).ok_or(LogError::Corrupt("dir: leaf block not mapped"))?;
        images.push((g.leafdb, new.render_leaf(sb.fsb_daddr(fsb), &uuid, &bests), BLFT_DIR_LEAF1));
    }
    for (off, img, tag) in images {
        let fsb = fsb_at(&fk, off).ok_or(LogError::Corrupt("dir: block not mapped"))?;
        let daddr = sb.fsb_daddr(fsb);
        let was_fresh = fresh.contains(&off) || (old.form == Form::Block) != (new.form == Form::Block) && off == 0
            // the leaf of a node-form directory becomes the leaf form's table
            || old.form == Form::Node && off == g.leafdb;
        let b = if was_fresh { a.xl.buf_get_new(a.tp, daddr, bb, tag)? } else { a.xl.buf_get(a.tp, daddr, bb, tag)? };
        let (lo, hi) = if was_fresh {
            (0, img.len())
        } else {
            match (b.iter().zip(img.iter()).position(|(x, y)| x != y), b.iter().zip(img.iter()).rposition(|(x, y)| x != y)) {
                (Some(l), Some(h)) => (l, h + 1),
                _ => (0, 0),
            }
        };
        if hi > lo {
            b.copy_from_slice(&img);
            a.xl.log_buf(a.tp, daddr, lo, hi - lo)?;
        }
    }
    Ok(())
}

/// The parent of directory `ino` (its ".."), whatever form the rest of it has.
pub fn dir_parent<D: LogDev>(xl: &XLog<D>, ino: u64) -> Result<u64> {
    let ip = xl.inode_view(ino)?;
    if be16(&ip, 2) & S_IFMT != S_IFDIR {
        return Err(LogError::Corrupt("dir: the parent is not a directory"));
    }
    let g = geo(xl, &ip)?;
    if ip[5] == FMT_LOCAL {
        let size = be64(&ip, 56) as usize;
        let il = if ip[DINODE_CORE_SIZE + 1] != 0 { 8 } else { 4 };
        if size < 2 + il || size > ip.len() - DINODE_CORE_SIZE {
            return Err(LogError::Corrupt("dir: short form size"));
        }
        let o = DINODE_CORE_SIZE + 2;
        return Ok(if il == 8 { be64(&ip, o) } else { be32(&ip, o) as u64 });
    }
    let (fk, _) = load_ro(xl, ino)?;
    let daddr = xl.sb.fsb_daddr(fsb_at(&fk, 0).ok_or(LogError::Corrupt("dir: no first data block"))?);
    let mut b = try_zeroed(g.bs)?;
    xl.read_cached(daddr, &mut b)?;
    let m = be32(&b, 0);
    if (m != DIR3_BLOCK_MAGIC && m != DIR3_DATA_MAGIC)
        || !xfs_core::crc::verify_cksum(&b, DIR3_CRC_OFF)
        || be64(&b, 8) != daddr
        || be64(&b, 40) != ino
        || b[DOTDOT_OFF + 8] != 2
        || &b[DOTDOT_OFF + 9..DOTDOT_OFF + 11] != b".."
    {
        return Err(LogError::Corrupt("dir: bad first data block"));
    }
    Ok(be64(&b, DOTDOT_OFF))
}

/// Look `name` up in directory `dp` as the cache sees it.
pub fn dir_lookup<D: LogDev>(xl: &XLog<D>, dp: u64, name: &[u8]) -> Result<Option<DEnt>> {
    if name == b"." {
        return Ok(Some(DEnt { name: name.to_vec(), ino: dp, ftype: FT_DIR }));
    }
    let d = Dir::load(xl, dp)?;
    if name == b".." {
        return Ok(Some(DEnt { name: name.to_vec(), ino: d.parent, ftype: FT_DIR }));
    }
    d.lookup(xl, name)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The forms tested here live in core.
    struct NoSrc;
    impl Src for NoSrc {
        fn read_fsb(&self, _fsb: u64, _b: &mut [u8]) -> Result<u64> {
            Err(LogError::Io)
        }
    }

    fn sf_dir(parent: u64) -> Dir {
        Dir { ino: 128, form: Form::Sf, parent, sf: Vec::new(), data: Vec::new(), node: None, g: Geo { bs: 4096, leafdb: DIR2_LEAF_OFFSET / 4096, fork_cap: 336 }, brk: 0 }
    }
    fn ent(i: usize, ino: u64) -> DEnt {
        DEnt { name: alloc::format!("entry_{:06}_xxxxxxxx", i).into_bytes(), ino, ftype: FT_REG_FILE }
    }

    /// i8count is the number of inode numbers above 32 bits, the parent's included (the verifier of
    /// Linux compares it with its own count), not the number of entries.
    #[test]
    fn sf_i8count_counts_wide_inodes() {
        let mut d = sf_dir(100);
        d.add(&NoSrc, ent(1, 200)).unwrap();
        d.add(&NoSrc, ent(2, 1 << 33)).unwrap();
        d.add(&NoSrc, ent(3, 300)).unwrap();
        d.add(&NoSrc, ent(4, (1 << 34) + 5)).unwrap();
        assert_eq!(d.form, Form::Sf);
        let b = d.sf_bytes();
        assert_eq!((b[0], b[1]), (4, 2));
        // the parent counts too
        let mut d = sf_dir(1 << 32);
        d.add(&NoSrc, ent(1, 200)).unwrap();
        d.add(&NoSrc, ent(2, 201)).unwrap();
        d.add(&NoSrc, ent(3, 1 << 40)).unwrap();
        let b = d.sf_bytes();
        assert_eq!((b[0], b[1]), (3, 2));
        let mut d = sf_dir(1 << 32);
        d.add(&NoSrc, ent(1, 200)).unwrap();
        d.add(&NoSrc, ent(2, 201)).unwrap();
        let b = d.sf_bytes();
        assert_eq!((b[0], b[1]), (2, 1));
        // narrow: 0
        let mut d = sf_dir(100);
        d.add(&NoSrc, ent(1, 200)).unwrap();
        assert_eq!(d.sf_bytes()[1], 0);
    }

    /// A short-form directory must never exceed the block-layout limit, even when the (large inode)
    /// fork could hold more: Linux's verifier rejects it.
    #[test]
    fn sf_stays_within_block_limit_large_fork() {
        let mut d = sf_dir(100);
        d.g.fork_cap = 1872;
        let mut went_block = false;
        for i in 0..400 {
            d.add(&NoSrc, DEnt { name: alloc::format!("{:03}", i).into_bytes(), ino: 1000 + i as u64, ftype: FT_REG_FILE }).unwrap();
            if d.form == Form::Sf {
                let sum: usize = d.sf.iter().map(|(_, e)| entsize(&e.name)).sum();
                assert!(FIRST0 + sum + (d.sf.len() + 2) * 8 + 8 <= 4096, "sf over block limit at {} sum {} n {}", i, sum, d.sf.len());
            } else {
                went_block = true;
            }
        }
        assert!(went_block);
    }

    /// Short-form offsets must stay inside the block the directory would have as a block directory
    /// (the limit of Linux: last end + (count + 2) * 8 + 8 <= blocksize), however long create/delete
    /// cycles run.
    #[test]
    fn sf_offsets_do_not_grow_forever() {
        let mut d = sf_dir(100);
        let mut live = alloc::collections::VecDeque::new();
        for i in 0..3000 {
            let e = ent(i, 1000 + i as u64);
            live.push_back(e.name.clone());
            d.add(&NoSrc, e).unwrap();
            if live.len() > 5 {
                d.remove(&NoSrc, &live.pop_front().unwrap()).unwrap();
            }
            assert_eq!(d.form, Form::Sf);
            let end = d.sf.last().map_or(FIRST0, |(o, l)| *o as usize + entsize(&l.name));
            assert!(end + (d.sf.len() + 2) * 8 + 8 <= 4096, "cycle {} end {}", i, end);
            let mut prev = FIRST0;
            for (o, e) in &d.sf {
                assert!(*o as usize >= prev, "offsets overlap or run backwards at cycle {}", i);
                prev = *o as usize + entsize(&e.name);
            }
        }
    }
}
