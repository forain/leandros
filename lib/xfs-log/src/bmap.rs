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
//!   else btree format. The tree is rebuilt from the sorted extent list on every store (blocks are
//!   reused in order, evenly filled so no block is below the minimum, siblings relinked), and only
//!   blocks whose bytes changed are logged. Whole blocks are logged, as Linux replays them by LSN.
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
}

/// One bmbt block of the tree shape: its block, its record (leaf) or child (node) count, and its
/// first key (start offset).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Nd {
    pub fsb: u64,
    pub n: usize,
    pub key: u64,
}

/// Room `load` leaves in the extent list on top of what is mapped: the edits of one transaction
/// (a cut or a conversion adds at most two entries, a batch is at most 32 pieces) then never
/// allocate, and a failed allocation is answered before the transaction changed anything.
pub const FORK_SLACK: usize = 80;
/// Most extents one `alloc_range_n` call can add (its room is reserved up front); a hole that
/// needs more is reported as only partly mapped.
pub const ALLOC_EXT_CAP: usize = 8192;

/// Do `a` and `b` (in file order) continue each other, with equal state and a length a record holds?
fn joins(a: &Ext, b: &Ext) -> bool {
    a.end() == b.off && a.fsb + a.len as u64 == b.fsb && a.unw == b.unw && a.len as u64 + b.len as u64 <= MAXEXTLEN as u64
}

/// Sort and merge neighbours that continue each other in file and disk, with equal state. In place:
/// nothing is allocated.
pub fn norm(v: &mut Vec<Ext>) {
    if !v.windows(2).all(|w| w[0].off <= w[1].off) {
        v.sort_unstable_by_key(|e| e.off);
    }
    let mut w = 0;
    for r in 0..v.len() {
        let e = v[r];
        if w > 0 && joins(&v[w - 1], &e) {
            v[w - 1].len += e.len;
        } else {
            v[w] = e;
            w += 1;
        }
    }
    v.truncate(w);
}

impl Fork {
    /// Make room for `extra` more extents (nothing changes when this fails). Call it before the
    /// transaction changes anything; the edits below then never allocate.
    pub fn reserve(&mut self, extra: usize) -> Result<()> {
        self.exts.try_reserve_exact(extra).map_err(|_| LogError::NoMemory)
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
        let (mut acc, mut first, mut last) = (e, i, i);
        if i > 0 && joins(&self.exts[i - 1], &acc) {
            acc = Ext { len: self.exts[i - 1].len + acc.len, ..self.exts[i - 1] };
            first = i - 1;
        }
        if i < self.exts.len() && joins(&acc, &self.exts[i]) {
            acc.len += self.exts[i].len;
            last = i + 1;
        }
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
        if len == 0 {
            return Ok(Vec::new());
        }
        let end = off.saturating_add(len);
        let (i, j) = self.range_idx(off, end);
        let mut gone = Vec::new();
        gone.try_reserve_exact(j - i).map_err(|_| LogError::NoMemory)?;
        self.reserve(1)?;
        self.cut_core(off, end, |x| gone.push(x));
        Ok(gone)
    }

    /// Split the extent at index `i` at file block `at` (inside it); room for one more is there.
    fn split_at(&mut self, i: usize, at: u64) {
        let e = self.exts[i];
        self.exts[i] = Ext { len: (at - e.off) as u32, ..e };
        self.exts.insert(i + 1, Ext { off: at, fsb: e.fsb + (at - e.off), len: (e.end() - at) as u32, unw: e.unw });
    }

    /// Set the unwritten state of the mapped part of [off, off + len); returns the pieces whose
    /// state changed (with their old state). In place: the extents at the two ends are split, the
    /// state of the ones inside is changed, and the neighbours that now continue each other merge.
    /// The room is taken first: on an error the list is as it was.
    pub fn set_unw(&mut self, off: u64, len: u64, unw: bool) -> Result<Vec<Ext>> {
        let mut changed = Vec::new();
        if len == 0 {
            return Ok(changed);
        }
        let end = off.saturating_add(len);
        let (mut i, mut j) = self.range_idx(off, end);
        let n = self.exts[i..j].iter().filter(|e| e.unw != unw).count();
        changed.try_reserve_exact(n).map_err(|_| LogError::NoMemory)?;
        if n == 0 {
            return Ok(changed);
        }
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
        Ok(changed)
    }
}

fn fork_size(ip: &[u8]) -> usize {
    let fo = ip[82] as usize;
    if fo != 0 {
        fo * 8
    } else {
        ip.len() - DINODE_CORE_SIZE
    }
}

fn nr64(ip: &[u8]) -> bool {
    be64(ip, 120) & DIFLAG2_NREXT64 != 0
}

/// Read the data fork of `ino` as the cache sees it (the inode is held by `tp`).
pub fn load<D: LogDev>(xl: &mut XLog<D>, tp: &mut Txn, ino: u64) -> Result<Fork> {
    let ip = try_bytes(xl.inode_mut(tp, ino)?)?;
    parse(xl, ino, &ip)
}

/// The data fork and the size (bytes) of `ino` as the cache sees it, nothing held.
pub fn load_ro<D: LogDev>(xl: &XLog<D>, ino: u64) -> Result<(Fork, u64)> {
    let ip = xl.inode_view(ino)?;
    Ok((parse(xl, ino, &ip)?, be64(&ip, 56)))
}

/// The extents as Linux accepts them (xfs_bmap_validate_extent and the order check of its btree and
/// extent list): not empty, ascending without overlap, inside the file offset space, inside one AG
/// and off its headers, off the log. The batch loops and every data write rely on it.
fn check_exts(sb: &xfs_core::sb::Superblock, v: &[Ext]) -> Result<()> {
    let agmask = (1u64 << sb.agblklog) - 1;
    // superblock, AGF, AGI and AGFL: four sectors
    let hdr = (4 * 512u64).div_ceil(sb.blocksize as u64);
    let mut prev = 0u64;
    for e in v {
        let (ag, bno, len) = (e.fsb >> sb.agblklog, e.fsb & agmask, e.len as u64);
        let space = ag < sb.agcount as u64 && bno >= hdr && bno + len <= sb.ag_blocks(ag as u32) as u64;
        let log = e.fsb < sb.logstart + sb.logblocks as u64 && e.fsb + len > sb.logstart && sb.logstart != 0;
        if len == 0 || e.off < prev || e.end() > 1 << 54 || !space || log {
            return Err(LogError::Corrupt("bmap: bad extent record"));
        }
        prev = e.end();
    }
    Ok(())
}

fn parse<D: LogDev>(xl: &XLog<D>, ino: u64, ip: &[u8]) -> Result<Fork> {
    let (fmt, n, fk) = {
        let dsz = fork_size(ip);
        let n = if nr64(ip) { be64(ip, 24) } else { be32(ip, 76) as u64 };
        (ip[5], n as usize, try_bytes(&ip[DINODE_CORE_SIZE..DINODE_CORE_SIZE + dsz])?)
    };
    let mut f = Fork::default();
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
            if lvl == 0 || lvl > 12 || nr > maxr {
                return Err(LogError::Corrupt("bmap: bad btree root"));
            }
            // no more extents than blocks: a hostile count does not ask for the memory of a huge list
            f.exts.try_reserve_exact(n.min(xl.sb.dblocks as usize) + FORK_SLACK).map_err(|_| LogError::NoMemory)?;
            f.shape = vec![Vec::new(); lvl as usize];
            for i in 0..nr {
                walk(xl, ino, be64(&fk, 4 + maxr * 8 + i * 8), lvl - 1, &mut f)?;
            }
            if f.exts.len() != n {
                return Err(LogError::Corrupt("bmap: extent count differs from the tree"));
            }
        }
        _ => return Err(LogError::Unsupported("bmap: data fork format")),
    }
    check_exts(&xl.sb, &f.exts)?;
    Ok(f)
}

fn walk<D: LogDev>(xl: &XLog<D>, ino: u64, fsb: u64, level: u16, f: &mut Fork) -> Result<()> {
    let bs = xl.sb.blocksize as usize;
    let mut b = vec![0u8; bs];
    xl.read_cached(xl.sb.fsb_daddr(fsb), &mut b)?;
    if be32(&b, 0) != MAGIC_BMBT || be64(&b, 56) != ino || be16(&b, 4) != level {
        return Err(LogError::Corrupt("bmap: bad bmbt block"));
    }
    f.bmbt.try_reserve(1).map_err(|_| LogError::NoMemory)?;
    f.bmbt.push(fsb);
    let nr = be16(&b, 6) as usize;
    let maxb = (bs - BM_HDR) / 16;
    if nr > maxb {
        return Err(LogError::Corrupt("bmap: bmbt numrecs"));
    }
    let key = if nr == 0 { 0 } else if level == 0 { BmbtRec::parse(&b[BM_HDR..BM_HDR + 16]).startoff } else { be64(&b, BM_HDR) };
    f.shape[level as usize].try_reserve(1).map_err(|_| LogError::NoMemory)?;
    f.shape[level as usize].push(Nd { fsb, n: nr, key });
    for i in 0..nr {
        if level == 0 {
            let r = BmbtRec::parse(&b[BM_HDR + i * 16..BM_HDR + i * 16 + 16]);
            f.exts.try_reserve(1).map_err(|_| LogError::NoMemory)?;
            f.exts.push(Ext { off: r.startoff, fsb: r.startblock, len: r.blockcount, unw: r.unwritten });
        } else {
            walk(xl, ino, be64(&b, BM_HDR + maxb * 8 + i * 8), level - 1, f)?;
        }
    }
    Ok(())
}

fn split_even(total: usize, k: usize) -> Vec<usize> {
    (0..k).map(|i| total / k + usize::from(i < total % k)).collect()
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

fn lock_ags<D: LogDev>(a: &mut Alloc<D>, blocks: &[u64]) -> Result<()> {
    let mut ags: Vec<u32> = blocks.iter().map(|&b| a.xl.sb.fsb_agno(b)).collect();
    ags.sort();
    ags.dedup();
    for ag in ags {
        a.xl.lock_ag(a.tp, ag)?;
    }
    Ok(())
}

fn free_bmbt<D: LogDev>(a: &mut Alloc<D>, d: &mut Dfops, ino: u64, fsb: u64) -> Result<()> {
    let bb = a.xl.sb.blocksize / 512;
    let daddr = a.xl.sb.fsb_daddr(fsb);
    a.xl.buf_inval(a.tp, daddr, bb, BLFT_BTREE)?;
    let e = ext_of(a, fsb, 1);
    if BROKEN_NO_BMBT_RMAP.load(core::sync::atomic::Ordering::Relaxed) {
        return a.free_extent(d, e, Owner::None);
    }
    a.free_extent(d, e, Owner::File { ino, off: 0, flags: RMAP_BMBT_BLOCK })
}

fn alloc_bmbt<D: LogDev>(a: &mut Alloc<D>, d: &mut Dfops, ino: u64) -> Result<u64> {
    let sb = a.xl.sb.clone();
    let owner = if BROKEN_NO_BMBT_RMAP.load(core::sync::atomic::Ordering::Relaxed) { Owner::None } else { Owner::File { ino, off: 0, flags: RMAP_BMBT_BLOCK } };
    let req = Req { minlen: 1, maxlen: 1, near: None, exact: false, owner };
    let e = a.alloc_vextent(d, sb.ino_agno(ino), &req)?.ok_or(LogError::NoSpace)?;
    Ok(((e.agno as u64) << sb.agblklog) | e.agbno as u64)
}

/// A group of a level being planned: the block it keeps (None: a new one is needed) and its size.
type Grp = (Option<u64>, usize);

/// Bring a level's groups within [`minb`, `maxb`] records: an overfull group is split evenly
/// (the first part keeps the block), a short one is merged with a neighbour (or, when the two do
/// not fit one block, the two share evenly). Blocks that vanish are appended to `freed`. With a
/// single group any size is fine (a lone block under the root).
fn balance(mut g: Vec<Grp>, maxb: usize, minb: usize, freed: &mut Vec<u64>) -> Vec<Grp> {
    let mut i = 0;
    while i < g.len() {
        if g[i].1 > maxb {
            let sizes = split_even(g[i].1, g[i].1.div_ceil(maxb));
            g[i].1 = sizes[0];
            for (j, &s) in sizes.iter().enumerate().skip(1) {
                g.insert(i + j, (None, s));
            }
        }
        i += 1;
    }
    while g.len() > 1 {
        let Some(i) = g.iter().position(|x| x.1 < minb) else { break };
        let j = if i + 1 < g.len() { i + 1 } else { i - 1 };
        let (a, b) = (i.min(j), i.max(j));
        let total = g[a].1 + g[b].1;
        if total <= maxb {
            if let (Some(_), Some(x)) = (g[a].0, g[b].0) {
                freed.push(x);
            }
            g[a] = (g[a].0.or(g[b].0), total);
            g.remove(b);
        } else {
            g[a].1 = total - total / 2;
            g[b].1 = total / 2;
        }
    }
    g
}

/// The tree's new shape from its old one by local edits: every extent goes to the leaf whose key
/// range holds it, then over- and underfull blocks are split or merged level by level, and the
/// parents follow. None when the root would have to change height or overflow (the caller then
/// rebuilds).
fn plan_stable(fk: &Fork, maxb: usize, rootmax: usize, freed: &mut Vec<u64>) -> Option<Vec<Vec<Grp>>> {
    let old = &fk.shape;
    if old.is_empty() || old.iter().any(|l| l.is_empty()) {
        return None;
    }
    let minb = maxb / 2;
    let keys: Vec<u64> = old[0].iter().map(|x| x.key).collect();
    let mut sizes = vec![0usize; keys.len()];
    for e in &fk.exts {
        sizes[keys.partition_point(|&k| k <= e.off).saturating_sub(1)] += 1;
    }
    let g0: Vec<Grp> = old[0].iter().zip(sizes).map(|(nd, s)| (Some(nd.fsb), s)).collect();
    let mut cur = balance(g0, maxb, minb, freed);
    let mut out = vec![cur.clone()];
    for l in 1..old.len() {
        let mut parent: alloc::collections::BTreeMap<u64, usize> = alloc::collections::BTreeMap::new();
        let (mut p, mut left) = (0usize, old[l][0].n);
        for ch in &old[l - 1] {
            while left == 0 {
                p += 1;
                left = old[l].get(p)?.n;
            }
            parent.insert(ch.fsb, p);
            left -= 1;
        }
        let mut cnt = vec![0usize; old[l].len()];
        let mut last = 0usize;
        for (blk, _) in &cur {
            let q = blk.and_then(|b| parent.get(&b).copied()).unwrap_or(last);
            cnt[q] += 1;
            last = q;
        }
        let gl: Vec<Grp> = old[l].iter().zip(cnt).map(|(nd, c)| (Some(nd.fsb), c)).collect();
        cur = balance(gl, maxb, minb, freed);
        out.push(cur.clone());
    }
    let top = out.last().map_or(0, |t| t.len());
    if top == 0 || top > rootmax || (out.len() >= 2 && top < 2) {
        return None;
    }
    Some(out)
}

/// A full even rebuild's groups: `counts[l]` blocks at level l (leaves first).
fn plan_rebuild(n: usize, counts: &[usize]) -> Vec<Vec<Grp>> {
    let mut out = Vec::new();
    let mut items = n;
    for &k in counts {
        out.push(split_even(items, k).into_iter().map(|s| (None, s)).collect());
        items = k;
    }
    out
}

/// Take, in ascending order and before the transaction changes anything, the AG locks that the
/// fork's own blocks and the mapped pieces of `ranges` ((file block, length)) need, plus the
/// inode's AG (where new blocks are tried first). Later work then never asks for a lower AG than
/// one already held (the lock order), whatever AGs the data of a multi-AG file sits in.
pub fn lock_fork_ags<D: LogDev>(a: &mut Alloc<D>, ino: u64, fk: &Fork, ranges: &[(u64, u64)]) -> Result<()> {
    if a.xl.wr_break & WR_BREAK_LOCKS != 0 {
        return Ok(());
    }
    let sb = a.xl.sb.clone();
    let mut ags: Vec<u32> = fk.bmbt.iter().map(|&b| sb.fsb_agno(b)).collect();
    ags.push(sb.ino_agno(ino));
    for e in &fk.exts {
        if ranges.iter().any(|&(o, l)| e.off < o.saturating_add(l) && e.end() > o) {
            ags.push(sb.fsb_agno(e.fsb));
            ags.push(sb.fsb_agno(e.fsb + e.len as u64 - 1));
        }
    }
    ags.sort();
    ags.dedup();
    for ag in ags {
        a.xl.lock_ag(a.tp, ag)?;
    }
    Ok(())
}

/// Log reservation (bytes) for a transaction that changes the fork of `ino`: the base plus every
/// block of its tree (a rebuild logs them all), with slack for growth.
pub fn fork_res<D: LogDev>(xl: &XLog<D>, ino: u64, base: u32, extra: usize) -> Result<u32> {
    if xl.wr_break & WR_BREAK_REBUILD != 0 {
        return Ok(base);
    }
    let (fk, _) = load_ro(xl, ino)?;
    Ok(base + ((fk.bmbt.len() + 8 + extra) * (xl.sb.blocksize as usize + 256)) as u32)
}

/// Write the in-core fork back into the inode (and the bmbt blocks), logging everything.
/// `data_delta` is the change of data blocks since `load` (added minus removed), for di_nblocks.
///
/// An existing tree is edited locally: extents stay in the leaf whose key range holds them, only
/// leaves that changed are rewritten (and logged), over/underfull blocks are split or merged with
/// the parents following, and a block that is no longer needed is freed. Only a change of the
/// tree's height (or an overflowing root), or the first conversion from extents format, rebuilds
/// the tree from the sorted list (blocks reused, evenly filled).
pub fn store<D: LogDev>(a: &mut Alloc<D>, d: &mut Dfops, ino: u64, fk: &mut Fork, data_delta: i64) -> Result<()> {
    norm(&mut fk.exts);
    let sb = a.xl.sb.clone();
    let bs = sb.blocksize as usize;
    let bb = sb.blocksize / 512;
    let dsz = fork_size(a.xl.inode_mut(a.tp, ino)?);
    let n = fk.exts.len();
    let old_cnt = fk.bmbt.len() as i64;
    let rootmax = (dsz - 4) / 16;
    let maxb = (bs - BM_HDR) / 16;
    let as_extents = n * 16 <= dsz;
    if !as_extents && rootmax == 0 {
        return Err(LogError::Corrupt("bmap: the data fork has no room for a tree root"));
    }
    let mut freed: Vec<u64> = Vec::new();
    let mut plan: Vec<Vec<Grp>> = Vec::new();
    if !as_extents {
        let stable = if a.xl.wr_break & WR_BREAK_REBUILD != 0 { None } else { plan_stable(fk, maxb, rootmax, &mut freed) };
        match stable {
            Some(p) => plan = p,
            None => {
                freed.clear();
                let mut counts: Vec<usize> = Vec::new();
                let mut c = n.div_ceil(maxb);
                counts.push(c);
                while c > rootmax {
                    c = c.div_ceil(maxb);
                    counts.push(c);
                }
                plan = plan_rebuild(n, &counts);
                // every old block goes to the pool, the new tree takes from it
                freed = core::mem::take(&mut fk.bmbt);
            }
        }
    } else {
        freed = core::mem::take(&mut fk.bmbt);
    }
    // blocks for the groups that have none: the pool first, then new ones
    let mut pool = freed.into_iter();
    let mut ids: Vec<Vec<u64>> = Vec::new();
    for lv in &plan {
        let mut v = Vec::with_capacity(lv.len());
        for g in lv {
            v.push(match g.0 {
                Some(b) => b,
                None => match pool.next() {
                    Some(b) => b,
                    None => alloc_bmbt(a, d, ino)?,
                },
            });
        }
        ids.push(v);
    }
    // the rest of the pool is no longer needed (their AG locks are taken in order)
    let spare: Vec<u64> = pool.collect();
    lock_ags(a, &spare)?;
    for &b in &spare {
        free_bmbt(a, d, ino, b)?;
    }
    // build the blocks, leaves first
    let mut root = vec![0u8; dsz];
    let mut shape: Vec<Vec<Nd>> = Vec::new();
    if !as_extents {
        let levels = plan.len();
        // contents of the level below, as (key, fsb) for nodes
        let mut below: Vec<(u64, u64)> = Vec::new();
        for l in 0..levels {
            let k = plan[l].len();
            let items = if l == 0 { n } else { below.len() };
            if plan[l].iter().map(|g| g.1).sum::<usize>() != items {
                return Err(LogError::Corrupt("bmap: tree plan does not cover its items"));
            }
            let mut next: Vec<(u64, u64)> = Vec::new();
            let mut lvl_shape: Vec<Nd> = Vec::new();
            let mut pos = 0;
            for (i, g) in plan[l].iter().enumerate() {
                let (cnt, fsb) = (g.1, ids[l][i]);
                let mut nb = vec![0u8; bs];
                nb[0..4].copy_from_slice(&MAGIC_BMBT.to_be_bytes());
                nb[4..6].copy_from_slice(&(l as u16).to_be_bytes());
                nb[6..8].copy_from_slice(&(cnt as u16).to_be_bytes());
                let left = if i > 0 { ids[l][i - 1] } else { NULLFSB };
                let right = if i + 1 < k { ids[l][i + 1] } else { NULLFSB };
                nb[8..16].copy_from_slice(&left.to_be_bytes());
                nb[16..24].copy_from_slice(&right.to_be_bytes());
                nb[24..32].copy_from_slice(&sb.fsb_daddr(fsb).to_be_bytes());
                nb[40..56].copy_from_slice(&sb.block_uuid());
                nb[56..64].copy_from_slice(&ino.to_be_bytes());
                let first_key;
                if l == 0 {
                    first_key = fk.exts[pos].off;
                    for j in 0..cnt {
                        nb[BM_HDR + j * 16..BM_HDR + j * 16 + 16].copy_from_slice(&pack(&fk.exts[pos + j]));
                    }
                } else {
                    first_key = below[pos].0;
                    for j in 0..cnt {
                        nb[BM_HDR + j * 8..BM_HDR + j * 8 + 8].copy_from_slice(&below[pos + j].0.to_be_bytes());
                        nb[BM_HDR + maxb * 8 + j * 8..BM_HDR + maxb * 8 + j * 8 + 8].copy_from_slice(&below[pos + j].1.to_be_bytes());
                    }
                }
                pos += cnt;
                next.push((first_key, fsb));
                lvl_shape.push(Nd { fsb, n: cnt, key: first_key });
                let daddr = sb.fsb_daddr(fsb);
                let cur = a.xl.buf_get_new(a.tp, daddr, bb, BLFT_BTREE)?;
                // LSN and CRC are stamped at the home write: ignore them when comparing
                nb[32..40].copy_from_slice(&cur[32..40]);
                nb[64..68].copy_from_slice(&cur[64..68]);
                if cur[..] != nb[..] {
                    cur.copy_from_slice(&nb);
                    a.xl.log_buf(a.tp, daddr, 0, bs)?;
                }
            }
            shape.push(lvl_shape);
            below = next;
        }
        // root: level = number of block levels, keys then pointers spaced for the capacity
        root[0..2].copy_from_slice(&(levels as u16).to_be_bytes());
        root[2..4].copy_from_slice(&(below.len() as u16).to_be_bytes());
        for (j, (k, p)) in below.iter().enumerate() {
            root[4 + j * 8..12 + j * 8].copy_from_slice(&k.to_be_bytes());
            root[4 + rootmax * 8 + j * 8..12 + rootmax * 8 + j * 8].copy_from_slice(&p.to_be_bytes());
        }
    } else {
        for (i, e) in fk.exts.iter().enumerate() {
            root[i * 16..i * 16 + 16].copy_from_slice(&pack(e));
        }
    }
    {
        use core::sync::atomic::Ordering::Relaxed;
        STATS[0].fetch_max(n as u32, Relaxed);
        STATS[1].fetch_max(plan.len() as u32, Relaxed);
        if !as_extents {
            STATS[2].fetch_add(1, Relaxed);
        } else if old_cnt > 0 {
            STATS[3].fetch_add(1, Relaxed);
        }
    }
    fk.bmbt = shape.iter().rev().flat_map(|l| l.iter().map(|x| x.fsb)).collect();
    fk.shape = shape;
    let new_cnt = fk.bmbt.len() as i64;
    let ip = a.xl.inode_mut(a.tp, ino)?;
    ip[DINODE_CORE_SIZE..DINODE_CORE_SIZE + dsz].copy_from_slice(&root);
    ip[5] = if as_extents { 2 } else { 3 };
    if nr64(ip) {
        ip[24..32].copy_from_slice(&(n as u64).to_be_bytes());
    } else {
        ip[76..80].copy_from_slice(&(n as u32).to_be_bytes());
    }
    let nb = be64(ip, 64) as i64 + data_delta + (new_cnt - old_cnt);
    ip[64..72].copy_from_slice(&(nb as u64).to_be_bytes());
    if !as_extents && BROKEN_NO_ROOT.load(core::sync::atomic::Ordering::Relaxed) {
        // broken on purpose: the root change is never logged (only the core)
        return a.xl.log_inode(a.tp, ino);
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

/// Free every block of the attribute fork of `ino` (extents format): each block's buffer is invalidated
/// (leaf, node and remote value blocks are metadata) and its extent freed through `d` with the
/// attribute-fork owner flag, di_nblocks drops, and the fork is removed from the inode (forkoff 0,
/// no extents), as xfs_attr_inactive does. The AGs must be locked (`lock_fork_ags`).
pub fn free_attr_fork<D: LogDev>(a: &mut Alloc<D>, d: &mut Dfops, ino: u64, exts: &[Ext]) -> Result<()> {
    let sb = a.xl.sb.clone();
    let bb = (sb.blocksize / 512) as u32;
    let mut freed = 0u64;
    for e in exts {
        for i in 0..e.len as u64 {
            a.xl.buf_inval(a.tp, sb.fsb_daddr(e.fsb + i), bb, BLFT_ATTR_LEAF)?;
        }
        a.free_extent(d, ext_of(a, e.fsb, e.len), Owner::File { ino, off: e.off, flags: RMAP_ATTR_FORK })?;
        freed += e.len as u64;
    }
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
    let mut ch = fk.set_unw(off, len, to_unw)?;
    ch.sort_by_key(|p| p.fsb);
    lock_ags(a, &ch.iter().map(|p| p.fsb).collect::<Vec<_>>())?;
    for p in &ch {
        let e = ext_of(a, p.fsb, p.len);
        a.agfl_fix_soft(e.agno)?;
        let (old, new) = if to_unw { (0, RMAP_UNWRITTEN) } else { (RMAP_UNWRITTEN, 0) };
        a.rmap_unmap(e.agno, e.agbno, e.len, ino, rmap_pack(p.off, old))?;
        a.rmap_map(e.agno, e.agbno, e.len, ino, rmap_pack(p.off, new))?;
    }
    Ok(!ch.is_empty())
}
