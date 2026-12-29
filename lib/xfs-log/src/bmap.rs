//! Block mapping of a file's data fork (lane xfsbmap): the in-core extent list of an inode, map /
//! unmap / unwritten conversion on it, and writing it back as an extent list in the inode or as a
//! btree (inode root + bmbt blocks), converting between the two as the extent count crosses what the
//! inode's fork holds.
//!
//! Written from the book's "Data Extents" / "B+tree Extent List" chapters and from what Linux
//! replays and `xfs_repair -n` accepts (nothing of Linux's sources was read).
//!
//! Design points:
//! - The fork is edited in core (`Fork`), then `store` writes it: extents format when it fits,
//!   else btree format. An existing tree is edited locally (see `store`): only blocks whose bytes
//!   changed are logged, so the log space follows from the edits (`fork_res`). Whole blocks are
//!   logged, as Linux replays them by LSN.
//! - bmbt blocks: rmap owner = the inode, packed offset 0 with the bmbt flag, allocated and freed
//!   directly in the transaction (an RUI cannot carry the flag, see README); a freed block gets a
//!   cancel item.
//! - Data extents come from `alloc_range` (rmap map queued as RUI by the allocator) and go back
//!   through `unmap_range` (EFI + RUI queued): the caller finishes the `Dfops` after `store`.
//! - Unwritten <-> written conversion changes the rmap record's flag inside the transaction (unmap
//!   and map of the same blocks in the rmapbt), no intent: it is one atomic checkpoint.
use crate::defer::*;
use crate::space::*;
use crate::write::*;
use crate::*;
use alloc::vec;
use alloc::vec::Vec;
use xfs_core::allocfmt::*;
use xfs_core::btree::{BmbtRec, MAGIC_BMBT};
use xfs_core::inode::{DIFLAG2_NREXT64, DINODE_CORE_SIZE};
use xfs_core::util::{be16, be32, be64};

/// Bytes of the long-format (v5) bmbt block header.
pub const BM_HDR: usize = 72;
pub const NULLFSB: u64 = !0;
/// Longest extent a record can hold (21 bit count).
pub const MAXEXTLEN: u32 = (1 << 21) - 1;

/// One mapping of the data fork: `len` blocks of the file from block `off` at filesystem block
/// `fsb`, unwritten (reads as zeros) or written.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Ext {
    pub off: u64,
    pub fsb: u64,
    pub len: u32,
    pub unw: bool,
}

impl Ext {
    pub fn end(&self) -> u64 {
        self.off + self.len as u64
    }
}

/// The data fork in core: the extents (sorted, merged) and the bmbt blocks that hold them
/// (empty in extents format).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Fork {
    pub exts: Vec<Ext>,
    pub bmbt: Vec<u64>,
    /// The tree as it is on disk, level 0 (leaves) first, each level left to right (empty in
    /// extents format): `store` edits it locally instead of rebuilding every block.
    pub shape: Vec<Vec<Nd>>,
    /// The attribute fork of the inode, not its data fork.
    pub attr: bool,
    /// The file may have blocks that another mapping uses too (the inode says so).
    pub reflink: bool,
    /// Memory set aside for `store` (see `Room`).
    pub room: Room,
}

/// The memory `store` and `convert_range` work in, taken by `load` and `Fork::reserve`, that is before the
/// transaction changes anything: a failed allocation in the middle of a transaction would shut the
/// filesystem down.
#[derive(Debug, Default)]
pub struct Room {
    /// Records a tree block holds (0: the fork was not loaded from a volume, nothing is set aside).
    maxb: usize,
    /// Extents the edits since the shape was read can have added to a leaf, at most.
    added: usize,
    /// The new tree, levels as in `Fork::shape`; a block still to be chosen is NULLFSB. Empty between stores.
    plan: Vec<Vec<Nd>>,
    /// Blocks of the old tree that the new one can take.
    pool: Vec<u64>,
    /// One tree block, and the root in the inode.
    block: Vec<u8>,
    root: Vec<u8>,
    /// The pieces one conversion changes.
    changed: Vec<Ext>,
    /// File blocks [start, end) of all extents that the edits since the shape was read changed, added or removed: `store` does
    /// not look at a leaf outside of it. None: not known (the fork was not loaded, or edited past the methods of `Fork`).
    dirty: Option<(u64, u64)>,
}

/// Memory only: a copy starts without any, and it is no part of the value.
impl Clone for Room {
    fn clone(&self) -> Room {
        Room { maxb: self.maxb, added: self.added, dirty: self.dirty, ..Default::default() }
    }
}
impl PartialEq for Room {
    fn eq(&self, _: &Room) -> bool {
        true
    }
}
impl Eq for Room {}

/// Make the capacity of `v` at least `n` (fallible).
fn cap<T>(v: &mut Vec<T>, n: usize) -> Result<()> {
    v.try_reserve_exact(n.saturating_sub(v.len())).map_err(|_| LogError::NoMemory)
}

impl Room {
    /// Room for a store of at most `n` extents, `added` of them new since `shape`.
    ///
    /// A level of the edited tree has at most its old blocks plus one per added item: a split block held
    /// no more than it can before, so every block it splits into takes at least one added item, and
    /// each new block is one added item of the level above. A rebuilt level is evenly filled, and so is
    /// a level that the edit puts between the old top and the root.
    fn reserve(&mut self, shape: &[Vec<Nd>], bmbt: &mut Vec<u64>, n: usize, added: usize) -> Result<()> {
        if self.maxb == 0 {
            return Ok(());
        }
        // `c`: blocks of the level when the tree is rebuilt; `s`: when it is edited, with the levels that
        // the old top can put under the root
        let (mut c, mut s, mut l, mut total) = (n, 0usize, 0, 0usize);
        while c > 1 || s > 1 || l <= shape.len() {
            c = c.div_ceil(self.maxb);
            s = shape.get(l).map_or(s.div_ceil(self.maxb), |v| v.len() + added);
            let want = c.max(s);
            if l == self.plan.len() {
                self.plan.try_reserve(1).map_err(|_| LogError::NoMemory)?;
                self.plan.push(Vec::new());
            }
            cap(&mut self.plan[l], want)?;
            total += want;
            l += 1;
        }
        cap(&mut self.pool, bmbt.len())?;
        cap(bmbt, total)
    }
}

/// One bmbt block of the tree shape: its block, its record (leaf) or child (node) count, and its
/// first key (start offset).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Nd {
    pub fsb: u64,
    pub n: usize,
    pub key: u64,
}

/// Extents `load` leaves room for on top of what is mapped: the edits of one transaction
/// (a cut or a conversion adds at most two entries, a batch is at most 32 pieces) and the store after
/// them then take no memory, and a failed allocation is answered before the transaction changed anything.
pub const FORK_SLACK: usize = 80;
/// Most extents one `alloc_range_n` call can add (its room is reserved up front); a hole that
/// needs more is reported as only partly mapped.
pub const ALLOC_EXT_CAP: usize = 8192;

/// Do `a` and `b` (in file order) continue each other, with equal state and a length a record holds?
fn joins(a: &Ext, b: &Ext) -> bool {
    a.end() == b.off && a.fsb + a.len as u64 == b.fsb && a.unw == b.unw && a.len as u64 + b.len as u64 <= MAXEXTLEN as u64
}

/// Sort and merge neighbours that continue each other in file and disk, with equal state. In place:
/// nothing is allocated. Returns the file blocks [start, end) of what changed ((0, 0): nothing).
pub fn norm(v: &mut Vec<Ext>) -> (u64, u64) {
    let mut ch = (0, 0);
    if !v.windows(2).all(|w| w[0].off <= w[1].off) {
        v.sort_unstable_by_key(|e| e.off);
        ch = (0, u64::MAX);
    }
    let mut w = 0;
    for r in 0..v.len() {
        let e = v[r];
        if w > 0 && joins(&v[w - 1], &e) {
            v[w - 1].len += e.len;
            ch = hull(ch, v[w - 1].off, v[w - 1].end());
        } else {
            v[w] = e;
            w += 1;
        }
    }
    v.truncate(w);
    ch
}

/// The smallest range with `r` ((x, x): empty) and [off, end).
fn hull(r: (u64, u64), off: u64, end: u64) -> (u64, u64) {
    if r.0 == r.1 { (off, end) } else { (r.0.min(off), r.1.max(end)) }
}

impl Fork {
    /// The extents in [off, end) change: called with the outer ends of all of them, before and after.
    fn touch(&mut self, off: u64, end: u64) {
        if let Some(d) = &mut self.room.dirty {
            *d = hull(*d, off, end);
        }
    }

    /// Make room for `extra` more extents (nothing changes when this fails). Call it before the
    /// transaction changes anything; the edits below then never allocate.
    pub fn reserve(&mut self, extra: usize) -> Result<()> {
        self.exts.try_reserve_exact(extra).map_err(|_| LogError::NoMemory)?;
        self.room.reserve(&self.shape, &mut self.bmbt, self.exts.len() + extra, self.room.added + extra)
    }

    /// A copy of the list (fallible).
    pub fn try_clone_exts(&self) -> Result<Vec<Ext>> {
        let mut v = Vec::new();
        v.try_reserve_exact(self.exts.len()).map_err(|_| LogError::NoMemory)?;
        v.extend_from_slice(&self.exts);
        Ok(v)
    }

    /// The extent holding file block `off`.
    pub fn lookup(&self, off: u64) -> Option<Ext> {
        let i = self.exts.partition_point(|e| e.end() <= off);
        self.exts.get(i).copied().filter(|e| e.off <= off)
    }

    /// The first gap of [pos, end) not covered by an extent, as (start, length); a gap longer than
    /// the length's type comes in pieces (the next call, from the end of the piece, gives the rest).
    pub fn next_hole(&self, pos: u64, end: u64) -> Option<(u64, u32)> {
        let gap = |s: u64, e: u64| Some((s, (e - s).min(u32::MAX as u64) as u32));
        let mut cur = pos;
        let mut i = self.exts.partition_point(|e| e.end() <= cur);
        while cur < end {
            match self.exts.get(i) {
                Some(e) if e.off < end => {
                    if e.off > cur {
                        return gap(cur, e.off);
                    }
                    cur = e.end();
                    i += 1;
                }
                _ => return gap(cur, end),
            }
        }
        None
    }

    /// Blocks of [off, off + len) that no extent covers.
    pub fn hole_blocks(&self, off: u64, len: u64) -> u64 {
        let end = off.saturating_add(len);
        let (mut pos, mut n) = (off, 0u64);
        while let Some((s, l)) = self.next_hole(pos, end) {
            n += l as u64;
            pos = s + l as u64;
        }
        n
    }

    /// The gaps of [off, off + len) not covered by an extent, as (start, length); a gap longer than
    /// the length's type comes in pieces. At most `limit` of them.
    pub fn holes_limited(&self, off: u64, len: u64, limit: usize) -> Vec<(u64, u32)> {
        let end = off.saturating_add(len);
        let mut out = Vec::new();
        let mut pos = off;
        while out.len() < limit {
            let Some((s, l)) = self.next_hole(pos, end) else { break };
            out.push((s, l));
            pos = s + l as u64;
        }
        out
    }

    /// The gaps of [off, off + len) not covered by an extent, as (start, length); a gap longer than
    /// the length's type comes in pieces.
    pub fn holes(&self, off: u64, len: u64) -> Vec<(u64, u32)> {
        self.holes_limited(off, len, usize::MAX)
    }

    /// Add a mapping; the range must be a hole. In place (room for one more extent is asked for
    /// first: nothing changes when that fails), neighbours that continue it are merged.
    pub fn insert(&mut self, e: Ext) -> Result<()> {
        let i = self.exts.partition_point(|x| x.end() <= e.off);
        if e.len == 0 || self.exts.get(i).is_some_and(|x| x.off < e.end()) {
            return Err(LogError::Corrupt("bmap: map over a mapped range"));
        }
        self.reserve(1)?;
        // (also when it merges: the extent on the right can move to the leaf on the left)
        self.room.added += 1;
        let (mut acc, mut first, mut last) = (e, i, i);
        if i > 0 && joins(&self.exts[i - 1], &acc) {
            acc = Ext { len: self.exts[i - 1].len + acc.len, ..self.exts[i - 1] };
            first = i - 1;
        }
        if i < self.exts.len() && joins(&acc, &self.exts[i]) {
            acc.len += self.exts[i].len;
            last = i + 1;
        }
        self.touch(acc.off, acc.end());
        if first == last {
            self.exts.insert(first, acc);
        } else {
            self.exts[first] = acc;
            self.exts.drain(first + 1..last);
        }
        Ok(())
    }

    /// The indices [i, j) of the extents that overlap [off, end).
    fn range_idx(&self, off: u64, end: u64) -> (usize, usize) {
        let i = self.exts.partition_point(|e| e.end() <= off);
        (i, i + self.exts[i..].partition_point(|e| e.off < end))
    }

    /// Cut [off, end) out of the list in place, passing the removed (clipped) pieces to `sink`.
    /// Room for one more extent must be there (a cut in the middle of one extent splits it).
    fn cut_core(&mut self, off: u64, end: u64, mut sink: impl FnMut(Ext)) {
        let (i, j) = self.range_idx(off, end);
        if i == j {
            return;
        }
        let (first, last) = (self.exts[i], self.exts[j - 1]);
        self.touch(first.off, last.end());
        let head = (first.off < off).then(|| Ext { off: first.off, fsb: first.fsb, len: (off - first.off) as u32, unw: first.unw });
        let tail = (last.end() > end).then(|| Ext { off: end, fsb: last.fsb + (end - last.off), len: (last.end() - end) as u32, unw: last.unw });
        for k in i..j {
            let e = self.exts[k];
            let (s, t) = (e.off.max(off), e.end().min(end));
            sink(Ext { off: s, fsb: e.fsb + (s - e.off), len: (t - s) as u32, unw: e.unw });
        }
        match (head, tail) {
            (Some(h), Some(t)) if j - i == 1 => {
                self.exts.insert(i, h);
                self.exts[i + 1] = t;
                self.room.added += 1;
            }
            (h, t) => {
                let mut w = i;
                for x in [h, t].into_iter().flatten() {
                    self.exts[w] = x;
                    w += 1;
                }
                self.exts.drain(w..j);
            }
        }
    }

    /// Remove [off, off + len) from the mappings; returns the removed pieces (clipped). The room
    /// for the pieces and for a split is taken before the list changes: on an error it is as it was.
    pub fn cut(&mut self, off: u64, len: u64) -> Result<Vec<Ext>> {
        let mut gone = Vec::new();
        self.cut_into(off, len, &mut gone)?;
        Ok(gone)
    }

    /// `cut` with the pieces in a list of the caller (its old content goes): a list with room takes no memory.
    pub fn cut_into(&mut self, off: u64, len: u64, gone: &mut Vec<Ext>) -> Result<()> {
        gone.clear();
        if len == 0 {
            return Ok(());
        }
        let end = off.saturating_add(len);
        let (i, j) = self.range_idx(off, end);
        cap(gone, j - i)?;
        self.reserve(1)?;
        self.cut_core(off, end, |x| gone.push(x));
        Ok(())
    }

    /// Split the extent at index `i` at file block `at` (inside it); room for one more is there.
    fn split_at(&mut self, i: usize, at: u64) {
        let e = self.exts[i];
        self.room.added += 1;
        self.touch(e.off, e.end());
        self.exts[i] = Ext { len: (at - e.off) as u32, ..e };
        self.exts.insert(i + 1, Ext { off: at, fsb: e.fsb + (at - e.off), len: (e.end() - at) as u32, unw: e.unw });
    }

    /// Set the unwritten state of the mapped part of [off, off + len); returns the pieces whose
    /// state changed (with their old state). In place: the extents at the two ends are split, the
    /// state of the ones inside is changed, and the neighbours that now continue each other merge.
    /// The room is taken first: on an error the list is as it was.
    pub fn set_unw(&mut self, off: u64, len: u64, unw: bool) -> Result<Vec<Ext>> {
        let mut changed = Vec::new();
        self.set_unw_into(off, len, unw, &mut changed)?;
        Ok(changed)
    }

    /// `set_unw` with the pieces in a list of the caller (its old content goes).
    pub fn set_unw_into(&mut self, off: u64, len: u64, unw: bool, changed: &mut Vec<Ext>) -> Result<()> {
        changed.clear();
        if len == 0 {
            return Ok(());
        }
        let end = off.saturating_add(len);
        let (mut i, mut j) = self.range_idx(off, end);
        let n = self.exts[i..j].iter().filter(|e| e.unw != unw).count();
        if n == 0 {
            return Ok(());
        }
        cap(changed, n)?;
        self.reserve(2)?;
        // a split piece is shorter than the extent was: next to its neighbour it may fit one record now
        // (what kept them apart was the length), so the merge below looks one extent further out on that side
        let (mut ls, mut rs) = (0, 0);
        if self.exts[i].unw != unw && self.exts[i].off < off {
            self.split_at(i, off);
            i += 1;
            j += 1;
            ls = 1;
        }
        if self.exts[j - 1].unw != unw && self.exts[j - 1].end() > end {
            self.split_at(j - 1, end);
            rs = 1;
        }
        for e in &mut self.exts[i..j] {
            if e.unw != unw {
                changed.push(*e);
                e.unw = unw;
            }
        }
        // the state of the extents inside changed: merge them with each other and the two outside
        let (lo, hi) = (i.saturating_sub(1 + ls), (j + 1 + rs).min(self.exts.len()));
        self.touch(self.exts[lo].off, self.exts[hi - 1].end());
        let mut w = lo;
        for r in lo..hi {
            let x = self.exts[r];
            if w > lo && joins(&self.exts[w - 1], &x) {
                self.exts[w - 1].len += x.len;
            } else {
                self.exts[w] = x;
                w += 1;
            }
        }
        self.exts.drain(w..hi);
        Ok(())
    }
}

/// Where the data fork, or the attribute fork, lies in the inode: first byte and size. (A fork offset behind the end: empty.)
fn fork_at(ip: &[u8], attr: bool) -> (usize, usize) {
    let fo = DINODE_CORE_SIZE + ip[82] as usize * 8;
    match (attr, ip[82]) {
        (false, 0) => (DINODE_CORE_SIZE, ip.len() - DINODE_CORE_SIZE),
        (false, _) => (DINODE_CORE_SIZE, fo - DINODE_CORE_SIZE),
        (true, 0) => (ip.len(), 0),
        (true, _) => (fo.min(ip.len()), ip.len().saturating_sub(fo)),
    }
}

fn nr64(ip: &[u8]) -> bool {
    be64(ip, 120) & DIFLAG2_NREXT64 != 0
}

/// Read the data fork of `ino` as the cache sees it (the inode is held by `tp`).
pub fn load<D: LogDev>(xl: &mut XLog<D>, tp: &mut Txn, ino: u64) -> Result<Fork> {
    let ip = try_bytes(xl.inode_mut(tp, ino)?)?;
    let mut fk = parse(xl, ino, &ip)?;
    let bs = xl.sb.blocksize as usize;
    fk.room.maxb = (bs - BM_HDR) / 16;
    fk.room.dirty = Some((0, 0));
    cap(&mut fk.room.block, bs)?;
    cap(&mut fk.room.root, ip.len())?;
    cap(&mut fk.room.changed, FORK_SLACK)?;
    fk.reserve(FORK_SLACK)?;
    Ok(fk)
}

/// The data fork and the size (bytes) of `ino` as the cache sees it, nothing held.
pub fn load_ro<D: LogDev>(xl: &XLog<D>, ino: u64) -> Result<(Fork, u64)> {
    let ip = xl.inode_view(ino)?;
    Ok((parse(xl, ino, &ip)?, be64(&ip, 56)))
}

/// One extent as Linux accepts it: not empty, behind the one before it (`prev`: where that one ends), inside the file offset
/// space, inside one AG and off its headers, off the log. The batch loops and every data write rely on it. Returns its end.
fn check_ext(sb: &xfs_core::sb::Superblock, e: &Ext, prev: u64) -> Result<u64> {
    let agmask = (1u64 << sb.agblklog) - 1;
    // superblock, AGF, AGI and AGFL: four sectors
    let hdr = (4 * 512u64).div_ceil(sb.blocksize as u64);
    let (ag, bno, len) = (e.fsb >> sb.agblklog, e.fsb & agmask, e.len as u64);
    let space = ag < sb.agcount as u64 && bno >= hdr && bno + len <= sb.ag_blocks(ag as u32) as u64;
    let log = e.fsb < sb.logstart + sb.logblocks as u64 && e.fsb + len > sb.logstart && sb.logstart != 0;
    if len == 0 || e.off < prev || e.end() > xfs_core::btree::MAX_FILE_BLOCKS || !space || log {
        return Err(LogError::Corrupt("bmap: bad extent record"));
    }
    Ok(e.end())
}

/// `check_ext` for a whole list.
pub(crate) fn check_exts(sb: &xfs_core::sb::Superblock, v: &[Ext]) -> Result<()> {
    v.iter().try_fold(0, |prev, e| check_ext(sb, e, prev)).map(|_| ())
}

/// The attribute fork of `ino` (extents or btree format), with room for the edits of one transaction and its `store_fork`.
pub(crate) fn load_attr<D: LogDev>(xl: &XLog<D>, ino: u64) -> Result<Fork> {
    let ip = xl.inode_view(ino)?;
    let mut fk = parse_fork(xl, ino, &ip, true)?;
    let bs = xl.sb.blocksize as usize;
    fk.room.maxb = (bs - BM_HDR) / 16;
    fk.room.dirty = Some((0, 0));
    cap(&mut fk.room.block, bs)?;
    cap(&mut fk.room.root, ip.len())?;
    Ok(fk)
}

/// An attribute fork that has nothing yet, as `load_attr` returns one.
pub(crate) fn new_attr_fork<D: LogDev>(xl: &XLog<D>) -> Result<Fork> {
    let bs = xl.sb.blocksize as usize;
    let mut fk = Fork { attr: true, ..Default::default() };
    fk.room.maxb = (bs - BM_HDR) / 16;
    fk.room.dirty = Some((0, 0));
    cap(&mut fk.room.block, bs)?;
    cap(&mut fk.room.root, xl.sb.inodesize as usize)?;
    Ok(fk)
}

fn parse<D: LogDev>(xl: &XLog<D>, ino: u64, ip: &[u8]) -> Result<Fork> {
    parse_fork(xl, ino, ip, false)
}

fn parse_fork<D: LogDev>(xl: &XLog<D>, ino: u64, ip: &[u8], attr: bool) -> Result<Fork> {
    let (fmt, n, fk) = {
        let (at, sz) = fork_at(ip, attr);
        let n = match (attr, nr64(ip)) {
            (false, true) => be64(ip, 24),
            (false, false) | (true, true) => be32(ip, 76) as u64,
            (true, false) => be16(ip, 80) as u64,
        };
        (ip[if attr { 83 } else { 5 }], n as usize, try_bytes(ip.get(at..at + sz).ok_or(LogError::Corrupt("bmap: fork offset"))?)?)
    };
    let reflink = !attr && be64(ip, 120) & xfs_core::inode::DIFLAG2_REFLINK != 0;
    let mut f = Fork { attr, reflink, ..Default::default() };
    if fmt == 3 && fk.len() < 20 {
        return Err(LogError::Corrupt("bmap: no room for a btree root"));
    }
    match fmt {
        2 => {
            if n > fk.len() / 16 {
                return Err(LogError::Corrupt("bmap: extent count exceeds the fork"));
            }
            f.exts.try_reserve_exact(n + FORK_SLACK).map_err(|_| LogError::NoMemory)?;
            for i in 0..n {
                let r = BmbtRec::parse(&fk[i * 16..i * 16 + 16]);
                f.exts.push(Ext { off: r.startoff, fsb: r.startblock, len: r.blockcount, unw: r.unwritten });
            }
        }
        3 => {
            let (lvl, nr) = (be16(&fk, 0), be16(&fk, 2) as usize);
            let maxr = (fk.len() - 4) / 16;
            if lvl == 0 || lvl > xfs_core::btree::bmbt_max_level(xl.sb.blocksize) || nr > maxr {
                return Err(LogError::Corrupt("bmap: bad btree root"));
            }
            // the list grows with what the tree has: a wrong count does not ask for the memory of a huge one
            f.exts.try_reserve_exact(n.min(4096) + FORK_SLACK).map_err(|_| LogError::NoMemory)?;
            f.shape = vec![Vec::new(); lvl as usize];
            for i in 0..nr {
                walk(xl, ino, be64(&fk, 4 + maxr * 8 + i * 8), lvl - 1, n, &mut f)?;
            }
            if f.exts.len() != n {
                return Err(LogError::Corrupt("bmap: extent count differs from the tree"));
            }
            f.exts.try_reserve(FORK_SLACK).map_err(|_| LogError::NoMemory)?;
            return Ok(f); // `walk` checked every extent
        }
        _ => return Err(LogError::Unsupported("bmap: fork format")),
    }
    check_exts(&xl.sb, &f.exts)?;
    Ok(f)
}

/// The part of the tree below block `fsb`, `n` extents in the whole tree at most. Every block has to add extents in rising order,
/// so a block that is reached twice ends the walk.
fn walk<D: LogDev>(xl: &XLog<D>, ino: u64, fsb: u64, level: u16, n: usize, f: &mut Fork) -> Result<()> {
    let bs = xl.sb.blocksize as usize;
    // the block lies where an extent of one block could
    check_ext(&xl.sb, &Ext { off: 0, fsb, len: 1, unw: false }, 0)?;
    let mut b = vec![0u8; bs];
    xl.read_cached(xl.sb.fsb_daddr(fsb), &mut b)?;
    if be32(&b, 0) != MAGIC_BMBT || be64(&b, 56) != ino || be16(&b, 4) != level {
        return Err(LogError::Corrupt("bmap: bad bmbt block"));
    }
    f.bmbt.try_reserve(1).map_err(|_| LogError::NoMemory)?;
    f.bmbt.push(fsb);
    let nr = be16(&b, 6) as usize;
    let maxb = (bs - BM_HDR) / 16;
    if nr == 0 || nr > maxb || (level == 0 && f.exts.len() + nr > n) {
        return Err(LogError::Corrupt("bmap: bmbt numrecs"));
    }
    let key = if level == 0 { BmbtRec::parse(&b[BM_HDR..BM_HDR + 16]).startoff } else { be64(&b, BM_HDR) };
    f.shape[level as usize].try_reserve(1).map_err(|_| LogError::NoMemory)?;
    f.shape[level as usize].push(Nd { fsb, n: nr, key });
    for i in 0..nr {
        if level == 0 {
            let r = BmbtRec::parse(&b[BM_HDR + i * 16..BM_HDR + i * 16 + 16]);
            let e = Ext { off: r.startoff, fsb: r.startblock, len: r.blockcount, unw: r.unwritten };
            check_ext(&xl.sb, &e, f.exts.last().map_or(0, |p| p.end()))?;
            f.exts.try_reserve(1).map_err(|_| LogError::NoMemory)?;
            f.exts.push(e);
        } else {
            walk(xl, ino, be64(&b, BM_HDR + maxb * 8 + i * 8), level - 1, n, f)?;
        }
    }
    Ok(())
}

fn pack(e: &Ext) -> [u8; 16] {
    BmbtRec { startoff: e.off, startblock: e.fsb, blockcount: e.len, unwritten: e.unw }.pack()
}

fn ext_of(a: &Alloc<impl LogDev>, fsb: u64, len: u32) -> Extent {
    Extent { agno: a.xl.sb.fsb_agno(fsb), agbno: a.xl.sb.fsb_agbno(fsb), len }
}

/// Test hooks that break the writer on purpose (the crash matrix must fail on each).
/// Counters of what `store` did (tests): [most extents in one fork, deepest tree, stores as a tree,
/// stores as extents of a fork that was a tree, tree levels built (sum)].
pub static STATS: [core::sync::atomic::AtomicU32; 5] = [const { core::sync::atomic::AtomicU32::new(0) }; 5];

/// Tests: the AG every `alloc_range` starts in (u32::MAX: the inode's own AG), to spread a file's
/// data over several AGs in a chosen order.
pub const ALLOC_DESCEND: u32 = u32::MAX - 1;
static ALLOC_ROT: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);
pub static ALLOC_PREF: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(u32::MAX);

pub static BROKEN_NO_ROOT: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);
pub static BROKEN_NO_BMBT_RMAP: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);

/// Lock the AGs of `blocks` in ascending order. No list of them: this also runs after the first change.
fn lock_ags<D: LogDev>(a: &mut Alloc<D>, blocks: impl Iterator<Item = u64> + Clone) -> Result<()> {
    let sb = a.xl.sb.clone();
    let mut next = blocks.clone().map(|b| sb.fsb_agno(b)).min();
    while let Some(ag) = next {
        a.xl.lock_ag(a.tp, ag)?;
        next = blocks.clone().map(|b| sb.fsb_agno(b)).filter(|&x| x > ag).min();
    }
    Ok(())
}

fn free_bmbt<D: LogDev>(a: &mut Alloc<D>, d: &mut Dfops, ino: u64, fsb: u64, attr: bool) -> Result<()> {
    let bb = a.xl.sb.blocksize / 512;
    let daddr = a.xl.sb.fsb_daddr(fsb);
    a.xl.buf_inval(a.tp, daddr, bb, BLFT_BTREE)?;
    let e = ext_of(a, fsb, 1);
    if BROKEN_NO_BMBT_RMAP.load(core::sync::atomic::Ordering::Relaxed) {
        return a.free_extent(d, e, Owner::None);
    }
    a.free_extent(d, e, bmbt_owner(ino, attr))
}

/// The rmap owner of a block map block.
fn bmbt_owner(ino: u64, attr: bool) -> Owner {
    Owner::File { ino, off: 0, flags: RMAP_BMBT_BLOCK | if attr { RMAP_ATTR_FORK } else { 0 } }
}

fn alloc_bmbt<D: LogDev>(a: &mut Alloc<D>, d: &mut Dfops, ino: u64, attr: bool) -> Result<u64> {
    let sb = a.xl.sb.clone();
    let owner = if BROKEN_NO_BMBT_RMAP.load(core::sync::atomic::Ordering::Relaxed) { Owner::None } else { bmbt_owner(ino, attr) };
    let req = Req { minlen: 1, maxlen: 1, near: None, exact: false, owner };
    let e = a.alloc_vextent(d, sb.ino_agno(ino), &req)?.ok_or(LogError::NoSpace)?;
    Ok(((e.agno as u64) << sb.agblklog) | e.agbno as u64)
}

/// Bring a level's blocks within [`minb`, `maxb`] records: an overfull one is split evenly
/// (the first part keeps the block), a short one is merged with a neighbour (or, when the two do
/// not fit one block, the two share evenly). Blocks that vanish are appended to `freed`. With a
/// single block any size is fine (a lone block under the root). In place, the order stays.
fn balance(g: &mut Vec<Nd>, maxb: usize, minb: usize, freed: &mut Vec<u64>) {
    let mut i = 0;
    while i < g.len() {
        let t = g[i].n;
        if t > maxb {
            let k = t.div_ceil(maxb);
            g[i].n = t / k + usize::from(t % k > 0);
            for j in 1..k {
                g.insert(i + j, Nd { fsb: NULLFSB, n: t / k + usize::from(j < t % k), key: 0 });
            }
        }
        i += 1;
    }
    while g.len() > 1 {
        let Some(i) = g.iter().position(|x| x.n < minb) else { break };
        let j = if i + 1 < g.len() { i + 1 } else { i - 1 };
        let (a, b) = (i.min(j), i.max(j));
        let total = g[a].n + g[b].n;
        if total <= maxb {
            if g[a].fsb == NULLFSB {
                g[a].fsb = g[b].fsb;
            } else if g[b].fsb != NULLFSB {
                freed.push(g[b].fsb);
            }
            g[a].n = total;
            g.remove(b);
        } else {
            g[a].n = total - total / 2;
            g[b].n = total / 2;
        }
    }
}

/// The tree's new shape from its old one by local edits: every extent goes to the leaf whose key
/// range holds it, then over- and underfull blocks are split or merged level by level, and the
/// parents follow. A root that overflows hands its entries to a new level below it, and a root whose
/// only child fits into it takes the child's entries: the height changes without touching the other
/// blocks, so what a transaction logs follows from its edits, not from the size of the file (`fork_res`).
/// Returns the levels, None when the old shape cannot be followed (the caller then rebuilds).
/// `plan` has the levels of `old` and those `Room::reserve` adds, with room in each.
fn plan_stable(exts: &[Ext], old: &[Vec<Nd>], maxb: usize, rootmax: usize, plan: &mut [Vec<Nd>], freed: &mut Vec<u64>) -> Option<usize> {
    if old.is_empty() || old.iter().any(|l| l.is_empty()) {
        return None;
    }
    let minb = maxb / 2;
    for l in 0..old.len() {
        let (lower, rest) = plan.split_at_mut(l);
        let g = &mut rest[0];
        g.clear();
        g.extend(old[l].iter().map(|x| Nd { n: 0, ..*x }));
        if l == 0 {
            let mut i = 0;
            for e in exts {
                while i + 1 < g.len() && g[i + 1].key <= e.off {
                    i += 1;
                }
                g[i].n += 1;
            }
        } else {
            // a kept child goes to its old parent, a new one to the parent of the child on its left;
            // the kept ones are in the old order, so one pass over the old children finds them all
            let mut kids = old[l - 1].iter();
            let (mut p, mut left, mut last) = (0usize, old[l][0].n, 0usize);
            for ch in &lower[l - 1] {
                while ch.fsb != NULLFSB {
                    let k = kids.next()?;
                    while left == 0 {
                        p += 1;
                        left = old[l].get(p)?.n;
                    }
                    left -= 1;
                    if k.fsb == ch.fsb {
                        last = p;
                        break;
                    }
                }
                g[last].n += 1;
            }
        }
        balance(g, maxb, minb, freed);
    }
    let mut levels = old.len();
    while plan[levels - 1].len() > rootmax {
        let (lower, rest) = plan.split_at_mut(levels);
        fill_even(rest.first_mut()?, lower[levels - 1].len(), maxb);
        levels += 1;
    }
    while levels > 1 && plan[levels - 1].len() == 1 && plan[levels - 1][0].n <= rootmax {
        let b = plan[levels - 1][0].fsb;
        if b != NULLFSB {
            freed.push(b);
        }
        plan[levels - 1].clear();
        levels -= 1;
    }
    (!plan[levels - 1].is_empty()).then_some(levels)
}

/// The blocks of a new level over `items` entries, evenly filled. Returns how many.
fn fill_even(g: &mut Vec<Nd>, items: usize, maxb: usize) -> usize {
    let k = items.div_ceil(maxb);
    g.clear();
    g.extend((0..k).map(|i| Nd { fsb: NULLFSB, n: items / k + usize::from(i < items % k), key: 0 }));
    k
}

/// A full rebuild, every level evenly filled. Returns the levels.
fn plan_rebuild(n: usize, maxb: usize, rootmax: usize, plan: &mut [Vec<Nd>]) -> usize {
    let (mut items, mut l) = (n, 0);
    loop {
        let k = fill_even(&mut plan[l], items, maxb);
        items = k;
        l += 1;
        if k <= rootmax {
            return l;
        }
    }
}

/// Take, in ascending order and before the transaction changes anything, the AG locks that the
/// fork's own blocks and the mapped pieces of `ranges` ((file block, length)) need, plus the
/// inode's AG (where new blocks are tried first). Later work then never asks for a lower AG than
/// one already held (the lock order), whatever AGs the data of a multi-AG file sits in.
pub fn lock_fork_ags<D: LogDev>(a: &mut Alloc<D>, ino: u64, fk: &Fork, ranges: &[(u64, u64)]) -> Result<()> {
    lock_fork_ags_and(a, ino, fk, ranges, None)
}
/// `lock_fork_ags`, with the AG of blocks that the fork does not map yet.
pub(crate) fn lock_fork_ags_and<D: LogDev>(a: &mut Alloc<D>, ino: u64, fk: &Fork, ranges: &[(u64, u64)], also: Option<u32>) -> Result<()> {
    if a.xl.wr_break & WR_BREAK_LOCKS != 0 {
        return Ok(());
    }
    let sb = a.xl.sb.clone();
    // sorted, each once: no longer than the volume has AGs, whatever the file
    let mut ags: Vec<u32> = Vec::new();
    let mut add = |ag: u32| -> Result<()> {
        if let Err(i) = ags.binary_search(&ag) {
            ags.try_reserve(1).map_err(|_| LogError::NoMemory)?;
            ags.insert(i, ag);
        }
        Ok(())
    };
    add(sb.ino_agno(ino))?;
    if let Some(ag) = also {
        add(ag)?;
    }
    for &b in &fk.bmbt {
        add(sb.fsb_agno(b))?;
    }
    for e in &fk.exts {
        if ranges.iter().any(|&(o, l)| e.off < o.saturating_add(l) && e.end() > o) {
            add(sb.fsb_agno(e.fsb))?;
            add(sb.fsb_agno(e.fsb + e.len as u64 - 1))?;
        }
    }
    for ag in ags {
        a.xl.lock_ag(a.tp, ag)?;
    }
    Ok(())
}

/// Blocks of one tree level that `edits` changed extents can make `store` log: an edit touches the
/// block that holds the extent and, when extents merge, the one next to it; a block that splits, or
/// joins its neighbour, changes the new one and the sibling pointer of the next. The constant covers
/// the two ends of a range that is cut out (what lies between them is freed, not logged).
const fn path_blocks(edits: usize) -> usize {
    edits.saturating_mul(4).saturating_add(8)
}

/// Log reservation (bytes) for a transaction that changes at most `extra` extents of the fork of
/// `ino` and maps or cuts out whole ranges next to them: the base plus the tree blocks on the way to
/// the changed extents, as Linux counts them, and never more than the whole tree with slack for growth.
/// It does not grow with the file: a file of millions of extents can still be changed.
pub fn fork_res<D: LogDev>(xl: &XLog<D>, ino: u64, base: u32, extra: usize) -> Result<u32> {
    if xl.wr_break & WR_BREAK_REBUILD != 0 {
        return Ok(base);
    }
    Ok(fork_res_of(xl, &load_ro(xl, ino)?.0, base, extra))
}

/// `fork_res` for a fork that is loaded already.
pub fn fork_res_of<D: LogDev>(xl: &XLog<D>, fk: &Fork, base: u32, extra: usize) -> u32 {
    let blocks = tree_log_blocks(&fk.shape, (xl.sb.blocksize as usize - BM_HDR) / 16, extra);
    let bytes = (blocks as u64).saturating_mul(xl.sb.blocksize as u64 + 256);
    u32::try_from(bytes).unwrap_or(u32::MAX).saturating_add(base)
}

/// Most blocks of a tree of this shape (blocks of `maxb` records) that `store` logs after `extra` edits.
fn tree_log_blocks(shape: &[Vec<Nd>], maxb: usize, extra: usize) -> usize {
    let all = shape.iter().map(|l| l.len()).sum::<usize>() + 8 + extra;
    let mut path = 8; // new levels under the root
    for l in shape {
        // blocks below the minimum are merged by the next store wherever they are (Linux leaves none)
        let short = if l.len() > 1 { l.iter().filter(|x| x.n < maxb / 2).count() } else { 0 };
        path += (l.len() + extra).min(path_blocks(extra) + 3 * short);
    }
    all.min(path)
}

/// Write the in-core fork back into the inode (and the bmbt blocks), logging everything.
/// `data_delta` is the change of data blocks since `load` (added minus removed), for di_nblocks.
///
/// An existing tree is edited locally: extents stay in the leaf whose key range holds them, only
/// leaves that changed are rewritten (and logged), over/underfull blocks are split or merged with
/// the parents following, and a block that is no longer needed is freed. The tree grows and loses
/// levels at the root. A leaf that no edit came near (`Room::dirty`) is not even looked at: a store costs
/// the list in memory, not every leaf of the file. Only the first conversion from extents format builds the tree from the sorted
/// list (evenly filled).
///
/// For an attribute fork (`Fork::attr`) the caller has set the fork offset in the inode and cleared the fork.
///
/// Takes no memory of its own when the fork came from `load` and its edits were within the room reserved.
pub fn store<D: LogDev>(a: &mut Alloc<D>, d: &mut Dfops, ino: u64, fk: &mut Fork, data_delta: i64) -> Result<()> {
    let merged = norm(&mut fk.exts);
    if merged.0 != merged.1 {
        fk.touch(merged.0, merged.1);
    }
    let dirty = fk.room.dirty;
    let sb = a.xl.sb.clone();
    let bs = sb.blocksize as usize;
    let bb = sb.blocksize / 512;
    let (at, dsz) = fork_at(a.xl.inode_mut(a.tp, ino)?, fk.attr);
    let n = fk.exts.len();
    let old_cnt = fk.bmbt.len() as i64;
    let rootmax = dsz.saturating_sub(4) / 16;
    let maxb = (bs - BM_HDR) / 16;
    let as_extents = n * 16 <= dsz;
    if !as_extents && rootmax == 0 {
        return Err(LogError::Corrupt("bmap: the fork has no room for a tree root"));
    }
    if fk.room.maxb == 0 {
        // a fork that was not loaded (a new inode's)
        fk.room.maxb = maxb;
    }
    // room is there already after `load`; a failure here is an error on a changed transaction
    fk.reserve(0)?;
    let mut room = core::mem::take(&mut fk.room);
    cap(&mut room.block, bs)?;
    cap(&mut room.root, dsz)?;
    let Room { plan, pool, block: nb, root, .. } = &mut room;
    pool.clear();
    let mut levels = 0;
    if !as_extents {
        let edited = if a.xl.wr_break & WR_BREAK_REBUILD != 0 { None } else { plan_stable(&fk.exts, &fk.shape, maxb, rootmax, plan, pool) };
        levels = match edited {
            Some(l) => l,
            None => {
                // every old block goes to the pool, the new tree takes from it
                pool.clear();
                pool.extend_from_slice(&fk.bmbt);
                plan_rebuild(n, maxb, rootmax, plan)
            }
        };
    } else {
        pool.extend_from_slice(&fk.bmbt);
    }
    // blocks for the groups that have none: the pool first, then new ones
    let mut used = 0;
    for g in plan[..levels].iter_mut().flatten().filter(|g| g.fsb == NULLFSB) {
        g.fsb = match pool.get(used) {
            Some(&b) => {
                used += 1;
                b
            }
            None => alloc_bmbt(a, d, ino, fk.attr)?,
        };
    }
    // the rest of the pool is no longer needed (their AG locks are taken in order)
    let spare = &pool[used..];
    lock_ags(a, spare.iter().copied())?;
    for &b in spare {
        free_bmbt(a, d, ino, b, fk.attr)?;
    }
    // build the blocks, leaves first
    root.clear();
    root.resize(dsz, 0);
    if !as_extents {
        for l in 0..levels {
            let (lower, rest) = plan.split_at_mut(l);
            // the level below, its keys set: what a node points to
            let below: &[Nd] = lower.last().map_or(&[], |v| v);
            let lv = &mut rest[0];
            let k = lv.len();
            let items = if l == 0 { n } else { below.len() };
            if lv.iter().map(|g| g.n).sum::<usize>() != items {
                return Err(LogError::Corrupt("bmap: tree plan does not cover its items"));
            }
            let mut pos = 0;
            // the leaves as they were, in the same order, up to the one looked for (a block of the pool can stand anywhere: then
            // no leaf after it is found, and all are compared)
            let old: &[Nd] = if l == 0 { fk.shape.first().map_or(&[], |v| v) } else { &[] };
            let mut o = 0;
            for i in 0..k {
                let (cnt, fsb) = (lv[i].n, lv[i].fsb);
                let mut same = false;
                if let (Some(d), true) = (dirty, l == 0 && cnt > 0) {
                    while o < old.len() && old[o].fsb != fsb {
                        o += 1;
                    }
                    if let Some(was) = old.get(o) {
                        let (first, last) = (fk.exts[pos].off, fk.exts[pos + cnt - 1].end());
                        let nb_old = |j: Option<usize>| j.and_then(|j| old.get(j)).map(|x| x.fsb);
                        let nb_new = |j: Option<usize>| j.and_then(|j| lv.get(j)).map(|x| x.fsb);
                        same = was.n == cnt && was.key == first && (d.0 == d.1 || last <= d.0 || first >= d.1)
                            && nb_old(o.checked_sub(1)) == nb_new(i.checked_sub(1)) && nb_old(o.checked_add(1)) == nb_new(i.checked_add(1));
                    }
                }
                // (debug builds, the tests, compare all the same)
                if same && !cfg!(debug_assertions) {
                    lv[i].key = fk.exts[pos].off;
                    pos += cnt;
                    continue;
                }
                nb.clear();
                nb.resize(bs, 0);
                nb[0..4].copy_from_slice(&MAGIC_BMBT.to_be_bytes());
                nb[4..6].copy_from_slice(&(l as u16).to_be_bytes());
                nb[6..8].copy_from_slice(&(cnt as u16).to_be_bytes());
                let left = if i > 0 { lv[i - 1].fsb } else { NULLFSB };
                let right = if i + 1 < k { lv[i + 1].fsb } else { NULLFSB };
                nb[8..16].copy_from_slice(&left.to_be_bytes());
                nb[16..24].copy_from_slice(&right.to_be_bytes());
                nb[24..32].copy_from_slice(&sb.fsb_daddr(fsb).to_be_bytes());
                nb[40..56].copy_from_slice(&sb.block_uuid());
                nb[56..64].copy_from_slice(&ino.to_be_bytes());
                if l == 0 {
                    lv[i].key = fk.exts[pos].off;
                    for j in 0..cnt {
                        nb[BM_HDR + j * 16..BM_HDR + j * 16 + 16].copy_from_slice(&pack(&fk.exts[pos + j]));
                    }
                } else {
                    lv[i].key = below[pos].key;
                    for j in 0..cnt {
                        nb[BM_HDR + j * 8..BM_HDR + j * 8 + 8].copy_from_slice(&below[pos + j].key.to_be_bytes());
                        nb[BM_HDR + maxb * 8 + j * 8..BM_HDR + maxb * 8 + j * 8 + 8].copy_from_slice(&below[pos + j].fsb.to_be_bytes());
                    }
                }
                pos += cnt;
                let daddr = sb.fsb_daddr(fsb);
                let cur = a.xl.buf_get_new(a.tp, daddr, bb, BLFT_BTREE)?;
                // LSN and CRC are stamped at the home write: ignore them when comparing
                nb[32..40].copy_from_slice(&cur[32..40]);
                nb[64..68].copy_from_slice(&cur[64..68]);
                if cur[..] != nb[..] {
                    debug_assert!(!same, "bmap: a leaf outside the edited range changed");
                    cur.copy_from_slice(nb);
                    a.xl.log_buf(a.tp, daddr, 0, bs)?;
                }
            }
        }
        // root: level = number of block levels, keys then pointers spaced for the capacity
        let top = &plan[levels - 1];
        root[0..2].copy_from_slice(&(levels as u16).to_be_bytes());
        root[2..4].copy_from_slice(&(top.len() as u16).to_be_bytes());
        for (j, x) in top.iter().enumerate() {
            root[4 + j * 8..12 + j * 8].copy_from_slice(&x.key.to_be_bytes());
            root[4 + rootmax * 8 + j * 8..12 + rootmax * 8 + j * 8].copy_from_slice(&x.fsb.to_be_bytes());
        }
    } else {
        for (i, e) in fk.exts.iter().enumerate() {
            root[i * 16..i * 16 + 16].copy_from_slice(&pack(e));
        }
    }
    {
        use core::sync::atomic::Ordering::Relaxed;
        STATS[0].fetch_max(n as u32, Relaxed);
        STATS[1].fetch_max(levels as u32, Relaxed);
        if !as_extents {
            STATS[2].fetch_add(1, Relaxed);
        } else if old_cnt > 0 {
            STATS[3].fetch_add(1, Relaxed);
        }
    }
    fk.bmbt.clear();
    fk.bmbt.extend(plan[..levels].iter().rev().flatten().map(|x| x.fsb));
    core::mem::swap(&mut fk.shape, plan);
    fk.shape.truncate(levels);
    let new_cnt = fk.bmbt.len() as i64;
    let ip = a.xl.inode_mut(a.tp, ino)?;
    ip[at..at + dsz].copy_from_slice(root);
    ip[if fk.attr { 83 } else { 5 }] = if as_extents { 2 } else { 3 };
    match (fk.attr, nr64(ip)) {
        (false, true) => ip[24..32].copy_from_slice(&(n as u64).to_be_bytes()),
        (false, false) | (true, true) => ip[76..80].copy_from_slice(&(n as u32).to_be_bytes()),
        (true, false) => ip[80..82].copy_from_slice(&u16::try_from(n).map_err(|_| LogError::Corrupt("bmap: too many attribute extents"))?.to_be_bytes()),
    }
    let nblocks = be64(ip, 64) as i64 + data_delta + (new_cnt - old_cnt);
    ip[64..72].copy_from_slice(&(nblocks as u64).to_be_bytes());
    plan.iter_mut().for_each(|l| l.clear());
    room.added = 0;
    room.dirty = Some((0, 0));
    fk.room = room;
    if !as_extents && BROKEN_NO_ROOT.load(core::sync::atomic::Ordering::Relaxed) {
        // broken on purpose: the root change is never logged (only the core)
        return a.xl.log_inode(a.tp, ino);
    }
    if fk.attr {
        return a.xl.log_inode_afork(a.tp, ino);
    }
    a.xl.log_inode_fork(a.tp, ino)
}

/// Map the holes of [off, off + len) to new blocks (unwritten or written). The rmap records are
/// queued in `d`. Returns the blocks added. Out of space leaves what was mapped so far in `fk`:
/// the caller stores it (or cancels, before anything is dirty).
pub fn alloc_range<D: LogDev>(a: &mut Alloc<D>, d: &mut Dfops, ino: u64, fk: &mut Fork, off: u64, len: u64, unw: bool) -> Result<i64> {
    match alloc_range_p(a, d, ino, fk, off, len, unw)? {
        (added, false) => Ok(added),
        _ => Err(LogError::NoSpace),
    }
}

/// Like `alloc_range`, but running out of space is not an error here: returns the blocks added
/// and whether the range is only partly mapped (the caller stores the fork and commits what is
/// there, then reports ENOSPC).
pub fn alloc_range_p<D: LogDev>(a: &mut Alloc<D>, d: &mut Dfops, ino: u64, fk: &mut Fork, off: u64, len: u64, unw: bool) -> Result<(i64, bool)> {
    alloc_range_n(a, d, ino, fk, off, len, unw, usize::MAX)
}

/// `alloc_range_p` that stops after `max` new extents: on shattered free space one hole can need more
/// extents than a transaction can log. The second value also says so (`added` is not 0 then).
#[allow(clippy::too_many_arguments)]
pub fn alloc_range_n<D: LogDev>(a: &mut Alloc<D>, d: &mut Dfops, ino: u64, fk: &mut Fork, off: u64, len: u64, unw: bool, max: usize) -> Result<(i64, bool)> {
    let mut made = 0usize;
    let sb = a.xl.sb.clone();
    let mut added = 0i64;
    // room for every extent this call can add, asked for before the first allocation (an extent
    // takes a block at least; more than ALLOC_EXT_CAP of them is reported as partly mapped)
    let limit = max.min(ALLOC_EXT_CAP);
    fk.reserve(limit.min(fk.hole_blocks(off, len).min(usize::MAX as u64) as usize))?;
    let end = off.saturating_add(len);
    let mut pos = off;
    while let Some((ho, hl)) = fk.next_hole(pos, end) {
        pos = ho + hl as u64;
        let (mut cur, mut left) = (ho, hl);
        while left > 0 {
            if made >= limit {
                return Ok((added, true));
            }
            made += 1;
            let flags = if unw { RMAP_UNWRITTEN } else { 0 };
            let owner = Owner::File { ino, off: cur, flags };
            let want = left.min(MAXEXTLEN);
            // continue the neighbour on the left when possible
            let mut got = None;
            let pi = fk.exts.partition_point(|e| e.end() < cur);
            if let Some(p) = fk.exts.get(pi).filter(|e| e.end() == cur) {
                let (ag, bno) = (sb.fsb_agno(p.fsb + p.len as u64), sb.fsb_agbno(p.fsb + p.len as u64));
                if (p.fsb + p.len as u64) >> sb.agblklog == p.fsb >> sb.agblklog {
                    let req = Req { minlen: 1, maxlen: want, near: Some(bno), exact: true, owner };
                    got = a.alloc_vextent(d, ag, &req)?;
                }
            }
            if got.is_none() {
                let req = Req { minlen: 1, maxlen: want, near: None, exact: false, owner };
                let pref = match ALLOC_PREF.load(core::sync::atomic::Ordering::Relaxed) {
                    u32::MAX => sb.ino_agno(ino),
                    // rotate downwards: consecutive allocations land in descending AGs
                    ALLOC_DESCEND => sb.agcount - 1 - ALLOC_ROT.fetch_add(1, core::sync::atomic::Ordering::Relaxed) % sb.agcount,
                    p => p % sb.agcount,
                };
                got = a.alloc_vextent(d, pref, &req)?;
            }
            let Some(e) = got else { return Ok((added, true)) };
            let fsb = ((e.agno as u64) << sb.agblklog) | e.agbno as u64;
            fk.insert(Ext { off: cur, fsb, len: e.len, unw })?;
            added += e.len as i64;
            cur += e.len as u64;
            left -= e.len;
        }
    }
    Ok((added, false))
}

/// Remove [off, off + len) from the fork: the freed blocks and their rmap records are queued in
/// `d`. Returns minus the blocks removed.
pub fn unmap_range<D: LogDev>(a: &mut Alloc<D>, d: &mut Dfops, ino: u64, fk: &mut Fork, off: u64, len: u64) -> Result<i64> {
    let mut removed = 0i64;
    if len == 0 {
        return Ok(0);
    }
    let end = off.saturating_add(len);
    // one piece at a time, no list of them: room for the one split a cut can make is asked for first
    fk.reserve(1)?;
    let mut cur = off;
    loop {
        let i = fk.exts.partition_point(|e| e.end() <= cur);
        let Some(x) = fk.exts.get(i).copied().filter(|x| x.off < end) else { break };
        let (s, t) = (x.off.max(cur), x.end().min(end));
        let p = Ext { off: s, fsb: x.fsb + (s - x.off), len: (t - s) as u32, unw: x.unw };
        fk.cut_core(s, t, |_| {});
        let flags = if p.unw { RMAP_UNWRITTEN } else { 0 };
        a.free_extent(d, ext_of(a, p.fsb, p.len), Owner::File { ino, off: p.off, flags })?;
        removed -= p.len as i64;
        cur = t;
    }
    Ok(removed)
}

/// Free the tree blocks of an attribute fork that loses all its extents; their number. The caller resets the fork in the inode.
pub(crate) fn free_tree<D: LogDev>(a: &mut Alloc<D>, d: &mut Dfops, ino: u64, fk: &Fork) -> Result<i64> {
    for &b in &fk.bmbt {
        free_bmbt(a, d, ino, b, true)?;
    }
    Ok(fk.bmbt.len() as i64)
}

/// Free every block of the attribute fork `fk` of `ino`, and those of its tree: each block's buffer is invalidated
/// (leaf, node and remote value blocks are metadata) and its extent freed through `d` with the
/// attribute-fork owner flag, di_nblocks drops, and the fork is removed from the inode (forkoff 0,
/// no extents), as xfs_attr_inactive does. The AGs must be locked (`lock_fork_ags`).
pub fn free_attr_fork<D: LogDev>(a: &mut Alloc<D>, d: &mut Dfops, ino: u64, fk: &Fork) -> Result<()> {
    let sb = a.xl.sb.clone();
    let bb = (sb.blocksize / 512) as u32;
    let mut freed = 0u64;
    for e in &fk.exts {
        for i in 0..e.len as u64 {
            a.xl.buf_inval(a.tp, sb.fsb_daddr(e.fsb + i), bb, BLFT_ATTR_LEAF)?;
        }
        a.free_extent(d, ext_of(a, e.fsb, e.len), Owner::File { ino, off: e.off, flags: RMAP_ATTR_FORK })?;
        freed += e.len as u64;
    }
    freed += free_tree(a, d, ino, fk)? as u64;
    let nr64 = be64(a.xl.inode_view(ino)?.as_slice(), 120) & DIFLAG2_NREXT64 != 0;
    let ip = a.xl.inode_mut(a.tp, ino)?;
    let nb = be64(ip, 64);
    if nb < freed {
        return Err(LogError::Corrupt("attr fork: more blocks than di_nblocks"));
    }
    ip[64..72].copy_from_slice(&(nb - freed).to_be_bytes());
    if nr64 { ip[76..80].fill(0) } else { ip[80..82].fill(0) }
    ip[82] = 0;
    ip[83] = 2; // FMT_EXTENTS
    a.xl.log_inode(a.tp, ino)?;
    Ok(())
}

/// Change the unwritten state of the mapped part of [off, off + len): the fork and the rmap
/// records (flag) in this transaction. Returns whether anything changed.
pub fn convert_range<D: LogDev>(a: &mut Alloc<D>, ino: u64, fk: &mut Fork, off: u64, len: u64, to_unw: bool) -> Result<bool> {
    // the list of `load`: a later range of the same transaction takes no memory
    let mut ch = core::mem::take(&mut fk.room.changed);
    fk.set_unw_into(off, len, to_unw, &mut ch)?;
    ch.sort_unstable_by_key(|p| p.fsb);
    lock_ags(a, ch.iter().map(|p| p.fsb))?;
    for p in &ch {
        let e = ext_of(a, p.fsb, p.len);
        a.agfl_fix_soft(e.agno)?;
        let (old, new) = if to_unw { (0, RMAP_UNWRITTEN) } else { (RMAP_UNWRITTEN, 0) };
        a.rmap_unmap(e.agno, e.agbno, e.len, ino, rmap_pack(p.off, old))?;
        a.rmap_map(e.agno, e.agbno, e.len, ino, rmap_pack(p.off, new))?;
    }
    let any = !ch.is_empty();
    fk.room.changed = ch;
    Ok(any)
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::collections::BTreeMap;

    /// What a tree block says besides its address: its items and its neighbours.
    type Body = (Vec<(u64, u64, u32, bool)>, u64, u64);

    struct Tree {
        exts: Vec<Ext>,
        shape: Vec<Vec<Nd>>,
        body: BTreeMap<u64, Body>,
        next: u64,
    }

    impl Tree {
        /// The store of `new`: plans, takes blocks, and returns how many blocks it had to write.
        fn store(&mut self, new: Vec<Ext>, maxb: usize, rootmax: usize) -> usize {
            let mut pool = Vec::new();
            let mut plan: Vec<Vec<Nd>> = vec![Vec::new(); self.shape.len() + 3];
            let levels = match plan_stable(&new, &self.shape, maxb, rootmax, &mut plan, &mut pool) {
                Some(l) => l,
                None => {
                    assert!(self.shape.is_empty(), "an existing tree was built anew");
                    plan_rebuild(new.len(), maxb, rootmax, &mut plan)
                }
            };
            plan.truncate(levels);
            for g in plan.iter_mut().flatten().filter(|g| g.fsb == NULLFSB) {
                g.fsb = pool.pop().unwrap_or_else(|| {
                    self.next += 1;
                    self.next
                });
            }
            pool.iter().for_each(|b| drop(self.body.remove(b)));
            let (mut wrote, mut seen) = (0, 0);
            for l in 0..levels {
                let items: Vec<(u64, u64, u32, bool)> = if l == 0 { new.iter().map(|e| (e.off, e.fsb, e.len, e.unw)).collect() } else { plan[l - 1].iter().map(|x| (x.key, x.fsb, 0, false)).collect() };
                let g = &mut plan[l];
                assert_eq!(g.iter().map(|x| x.n).sum::<usize>(), items.len());
                let mut pos = 0;
                for i in 0..g.len() {
                    assert!(g[i].n <= maxb && (g.len() == 1 || g[i].n >= maxb / 2), "level {l}: {} records", g[i].n);
                    g[i].key = items[pos].0;
                    let left = if i > 0 { g[i - 1].fsb } else { NULLFSB };
                    let right = g.get(i + 1).map_or(NULLFSB, |x| x.fsb);
                    let b = (items[pos..pos + g[i].n].to_vec(), left, right);
                    pos += g[i].n;
                    seen += 1;
                    if self.body.get(&g[i].fsb) != Some(&b) {
                        wrote += 1;
                        self.body.insert(g[i].fsb, b);
                    }
                }
            }
            assert!(plan[levels - 1].len() <= rootmax);
            assert_eq!(self.body.len(), seen, "a block is lost, or used twice");
            (self.shape, self.exts) = (plan, new);
            wrote
        }
    }

    /// Single blocks at every other file block, so that nothing merges by itself.
    fn comb(n: u64) -> Vec<Ext> {
        (0..n).map(|i| Ext { off: i * 4, fsb: 1000 + i * 8, len: 3, unw: true }).collect()
    }

    /// Random edits: `fork_res` counts at least the blocks each one writes, while the tree grows and
    /// loses levels.
    #[test]
    fn the_reservation_covers_every_edit() {
        let mut x = 0x1234_5678_9abc_def1u64;
        let mut rnd = |n: u64| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            (x >> 11) % n
        };
        for (maxb, rootmax, n, rounds) in [(250usize, 21usize, 60_000u64, 300), (59, 9, 40_000, 600), (10, 4, 3000, 3000), (6, 3, 400, 6000)] {
            let mut t = Tree { exts: Vec::new(), shape: Vec::new(), body: BTreeMap::new(), next: 0 };
            t.store(comb(n), maxb, rootmax);
            let mut heights = alloc::collections::BTreeSet::new();
            for r in 0..rounds {
                heights.insert(t.shape.len());
                let mut fk = Fork { exts: t.exts.clone(), ..Default::default() };
                let last = fk.exts.last().map_or(0, |e| e.end()).max(100);
                // phases of growth and of removal, so that the height goes up and down
                let grow = r / (rounds / 6).max(1) % 2 == 0;
                let extra = match (grow, rnd(3)) {
                    (_, 0) => {
                        let k = 1 + rnd(32) as usize;
                        for _ in 0..k {
                            fk.set_unw(rnd(last), 1, rnd(2) == 0).unwrap();
                        }
                        2 * k
                    }
                    (true, _) => {
                        let (at, k) = (rnd(last + 50), 1 + rnd(32));
                        let mut made = 0;
                        for off in at.. {
                            if made == k {
                                break;
                            }
                            if fk.lookup(off).is_none() {
                                t.next += 10;
                                fk.insert(Ext { off, fsb: t.next * 1000, len: 1, unw: true }).unwrap();
                                made += 1;
                            }
                        }
                        2 * k as usize
                    }
                    (false, _) => {
                        let len = 1 + rnd(last / 6 + 1);
                        fk.cut(rnd(last), len).unwrap();
                        4
                    }
                };
                if fk.exts.len() <= rootmax {
                    break;
                }
                let bound = tree_log_blocks(&t.shape, maxb, extra);
                let wrote = t.store(fk.exts, maxb, rootmax);
                assert!(wrote <= bound, "maxb {maxb} round {r}: {wrote} blocks written, {bound} reserved ({extra} edits, {} extents)", t.exts.len());
            }
            assert!(heights.len() > 1, "maxb {maxb}: the height never changed: {heights:?}");
        }
    }

    /// The number the reservation stands on does not follow the size of the file.
    #[test]
    fn millions_of_extents_need_no_more_log_than_thousands() {
        let shape = |n: usize| {
            let mut plan = vec![Vec::new(); 6];
            let l = plan_rebuild(n, 251, 21, &mut plan);
            plan.truncate(l);
            plan
        };
        let (small, big) = (tree_log_blocks(&shape(200_000), 251, 64), tree_log_blocks(&shape(8_000_000), 251, 64));
        assert!(big < small + 300 && big * 4352 < 4 << 20, "{small} {big}");
        assert!(tree_log_blocks(&shape(300), 251, 4) <= 2 + 8 + 4);
    }
}
