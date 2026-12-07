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
}

/// Sort and merge neighbours that continue each other in file and disk, with equal state.
pub fn norm(v: &mut Vec<Ext>) {
    v.sort_by_key(|e| e.off);
    let mut out: Vec<Ext> = Vec::with_capacity(v.len());
    for e in v.drain(..) {
        if let Some(l) = out.last_mut() {
            if l.end() == e.off && l.fsb + l.len as u64 == e.fsb && l.unw == e.unw && l.len as u64 + e.len as u64 <= MAXEXTLEN as u64 {
                l.len += e.len;
                continue;
            }
        }
        out.push(e);
    }
    *v = out;
}

impl Fork {
    /// The extent holding file block `off`.
    pub fn lookup(&self, off: u64) -> Option<Ext> {
        let i = self.exts.partition_point(|e| e.end() <= off);
        self.exts.get(i).copied().filter(|e| e.off <= off)
    }

    /// The gaps of [off, off + len) not covered by an extent, as (start, length).
    pub fn holes(&self, off: u64, len: u64) -> Vec<(u64, u32)> {
        let mut out = Vec::new();
        let mut cur = off;
        let end = off + len;
        for e in &self.exts {
            if e.end() <= cur {
                continue;
            }
            if e.off >= end {
                break;
            }
            if e.off > cur {
                out.push((cur, (e.off - cur) as u32));
            }
            cur = e.end();
        }
        if cur < end {
            out.push((cur, (end - cur) as u32));
        }
        out
    }

    /// Add a mapping; the range must be a hole.
    pub fn insert(&mut self, e: Ext) -> Result<()> {
        if !self.holes(e.off, e.len as u64).iter().any(|h| h.0 == e.off && h.1 == e.len) {
            return Err(LogError::Corrupt("bmap: map over a mapped range"));
        }
        self.exts.push(e);
        norm(&mut self.exts);
        Ok(())
    }

    /// Remove [off, off + len) from the mappings; returns the removed pieces (clipped).
    pub fn cut(&mut self, off: u64, len: u64) -> Vec<Ext> {
        let end = off + len;
        let mut keep = Vec::with_capacity(self.exts.len() + 1);
        let mut gone = Vec::new();
        for e in self.exts.drain(..) {
            if e.end() <= off || e.off >= end {
                keep.push(e);
                continue;
            }
            let (s, t) = (e.off.max(off), e.end().min(end));
            if e.off < s {
                keep.push(Ext { off: e.off, fsb: e.fsb, len: (s - e.off) as u32, unw: e.unw });
            }
            gone.push(Ext { off: s, fsb: e.fsb + (s - e.off), len: (t - s) as u32, unw: e.unw });
            if t < e.end() {
                keep.push(Ext { off: t, fsb: e.fsb + (t - e.off), len: (e.end() - t) as u32, unw: e.unw });
            }
        }
        self.exts = keep;
        gone
    }

    /// Set the unwritten state of the mapped part of [off, off + len); returns the pieces whose
    /// state changed (with their old state).
    pub fn set_unw(&mut self, off: u64, len: u64, unw: bool) -> Vec<Ext> {
        let end = off + len;
        let mut changed = Vec::new();
        let mut out = Vec::with_capacity(self.exts.len() + 2);
        for e in self.exts.drain(..) {
            if e.end() <= off || e.off >= end || e.unw == unw {
                out.push(e);
                continue;
            }
            let (s, t) = (e.off.max(off), e.end().min(end));
            if e.off < s {
                out.push(Ext { off: e.off, fsb: e.fsb, len: (s - e.off) as u32, unw: e.unw });
            }
            let p = Ext { off: s, fsb: e.fsb + (s - e.off), len: (t - s) as u32, unw: e.unw };
            changed.push(p);
            out.push(Ext { unw, ..p });
            if t < e.end() {
                out.push(Ext { off: t, fsb: e.fsb + (t - e.off), len: (e.end() - t) as u32, unw: e.unw });
            }
        }
        self.exts = out;
        norm(&mut self.exts);
        changed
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
    let ip = xl.inode_mut(tp, ino)?.to_vec();
    parse(xl, ino, &ip)
}

/// The data fork and the size (bytes) of `ino` as the cache sees it, nothing held.
pub fn load_ro<D: LogDev>(xl: &XLog<D>, ino: u64) -> Result<(Fork, u64)> {
    let ip = xl.inode_view(ino)?;
    Ok((parse(xl, ino, &ip)?, be64(&ip, 56)))
}

fn parse<D: LogDev>(xl: &XLog<D>, ino: u64, ip: &[u8]) -> Result<Fork> {
    let (fmt, n, fk) = {
        let dsz = fork_size(ip);
        let n = if nr64(ip) { be64(ip, 24) } else { be32(ip, 76) as u64 };
        (ip[5], n as usize, ip[DINODE_CORE_SIZE..DINODE_CORE_SIZE + dsz].to_vec())
    };
    let mut f = Fork::default();
    match fmt {
        2 => {
            if n * 16 > fk.len() {
                return Err(LogError::Corrupt("bmap: extent count exceeds the fork"));
            }
            for i in 0..n {
                let r = BmbtRec::parse(&fk[i * 16..i * 16 + 16]);
                f.exts.push(Ext { off: r.startoff, fsb: r.startblock, len: r.blockcount, unw: r.unwritten });
            }
        }
        3 => {
            let (lvl, nr) = (be16(&fk, 0), be16(&fk, 2) as usize);
            let maxr = (fk.len() - 4) / 16;
            if lvl == 0 || nr > maxr {
                return Err(LogError::Corrupt("bmap: bad btree root"));
            }
            for i in 0..nr {
                walk(xl, ino, be64(&fk, 4 + maxr * 8 + i * 8), lvl - 1, &mut f)?;
            }
            if f.exts.len() != n {
                return Err(LogError::Corrupt("bmap: extent count differs from the tree"));
            }
        }
        _ => return Err(LogError::Unsupported("bmap: data fork format")),
    }
    Ok(f)
}

fn walk<D: LogDev>(xl: &XLog<D>, ino: u64, fsb: u64, level: u16, f: &mut Fork) -> Result<()> {
    let bs = xl.sb.blocksize as usize;
    let mut b = vec![0u8; bs];
    xl.read_cached(xl.sb.fsb_daddr(fsb), &mut b)?;
    if be32(&b, 0) != MAGIC_BMBT || be64(&b, 56) != ino || be16(&b, 4) != level {
        return Err(LogError::Corrupt("bmap: bad bmbt block"));
    }
    f.bmbt.push(fsb);
    let nr = be16(&b, 6) as usize;
    let maxb = (bs - BM_HDR) / 16;
    if nr > maxb {
        return Err(LogError::Corrupt("bmap: bmbt numrecs"));
    }
    for i in 0..nr {
        if level == 0 {
            let r = BmbtRec::parse(&b[BM_HDR + i * 16..BM_HDR + i * 16 + 16]);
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

/// Write the in-core fork back into the inode (and the bmbt blocks), logging everything.
/// `data_delta` is the change of data blocks since `load` (added minus removed), for di_nblocks.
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
    let mut counts: Vec<usize> = Vec::new();
    let as_extents = n * 16 <= dsz;
    if !as_extents {
        let mut c = (n + maxb - 1) / maxb;
        counts.push(c);
        while c > rootmax {
            c = (c + maxb - 1) / maxb;
            counts.push(c);
        }
    }
    let need: usize = counts.iter().sum();
    // blocks the tree no longer needs go first (their AG locks are taken in order)
    let mut blocks = core::mem::take(&mut fk.bmbt);
    let extra: Vec<u64> = if blocks.len() > need { blocks.split_off(need) } else { Vec::new() };
    lock_ags(a, &extra)?;
    for &b in &extra {
        free_bmbt(a, d, ino, b)?;
    }
    while blocks.len() < need {
        let b = alloc_bmbt(a, d, ino)?;
        blocks.push(b);
    }
    // build the blocks, top level first in `blocks`
    let mut root = vec![0u8; dsz];
    if !as_extents {
        let levels = counts.len();
        let mut at = 0;
        let mut ids: Vec<Vec<u64>> = vec![Vec::new(); levels];
        for l in (0..levels).rev() {
            ids[l] = blocks[at..at + counts[l]].to_vec();
            at += counts[l];
        }
        // contents of the level below, as (key, fsb) for nodes
        let mut below: Vec<(u64, u64)> = Vec::new();
        for l in 0..levels {
            let k = counts[l];
            let items = if l == 0 { n } else { below.len() };
            let sizes = split_even(items, k);
            let mut next: Vec<(u64, u64)> = Vec::new();
            let mut pos = 0;
            for (i, &cnt) in sizes.iter().enumerate() {
                let fsb = ids[l][i];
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
                let daddr = sb.fsb_daddr(fsb);
                let cur = a.xl.buf_get(a.tp, daddr, bb, BLFT_BTREE)?;
                // LSN and CRC are stamped at the home write: ignore them when comparing
                nb[32..40].copy_from_slice(&cur[32..40]);
                nb[64..68].copy_from_slice(&cur[64..68]);
                if cur[..] != nb[..] {
                    cur.copy_from_slice(&nb);
                    a.xl.log_buf(a.tp, daddr, 0, bs)?;
                }
            }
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
        STATS[1].fetch_max(counts.len() as u32, Relaxed);
        if !as_extents {
            STATS[2].fetch_add(1, Relaxed);
        } else if old_cnt > 0 {
            STATS[3].fetch_add(1, Relaxed);
        }
    }
    fk.bmbt = blocks;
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
    let sb = a.xl.sb.clone();
    let mut added = 0i64;
    for (ho, hl) in fk.holes(off, len) {
        let (mut cur, mut left) = (ho, hl);
        while left > 0 {
            let flags = if unw { RMAP_UNWRITTEN } else { 0 };
            let owner = Owner::File { ino, off: cur, flags };
            let want = left.min(MAXEXTLEN);
            // continue the neighbour on the left when possible
            let mut got = None;
            if let Some(p) = fk.exts.iter().find(|e| e.end() == cur) {
                let (ag, bno) = (sb.fsb_agno(p.fsb + p.len as u64), sb.fsb_agbno(p.fsb + p.len as u64));
                if (p.fsb + p.len as u64) >> sb.agblklog == p.fsb >> sb.agblklog {
                    let req = Req { minlen: 1, maxlen: want, near: Some(bno), exact: true, owner };
                    got = a.alloc_vextent(d, ag, &req)?;
                }
            }
            if got.is_none() {
                let req = Req { minlen: 1, maxlen: want, near: None, exact: false, owner };
                got = a.alloc_vextent(d, sb.ino_agno(ino), &req)?;
            }
            let e = got.ok_or(LogError::NoSpace)?;
            let fsb = ((e.agno as u64) << sb.agblklog) | e.agbno as u64;
            fk.insert(Ext { off: cur, fsb, len: e.len, unw })?;
            added += e.len as i64;
            cur += e.len as u64;
            left -= e.len;
        }
    }
    Ok(added)
}

/// Remove [off, off + len) from the fork: the freed blocks and their rmap records are queued in
/// `d`. Returns minus the blocks removed.
pub fn unmap_range<D: LogDev>(a: &mut Alloc<D>, d: &mut Dfops, ino: u64, fk: &mut Fork, off: u64, len: u64) -> Result<i64> {
    let mut removed = 0i64;
    for p in fk.cut(off, len) {
        let flags = if p.unw { RMAP_UNWRITTEN } else { 0 };
        a.free_extent(d, ext_of(a, p.fsb, p.len), Owner::File { ino, off: p.off, flags })?;
        removed -= p.len as i64;
    }
    Ok(removed)
}

/// Change the unwritten state of the mapped part of [off, off + len): the fork and the rmap
/// records (flag) in this transaction. Returns whether anything changed.
pub fn convert_range<D: LogDev>(a: &mut Alloc<D>, ino: u64, fk: &mut Fork, off: u64, len: u64, to_unw: bool) -> Result<bool> {
    let mut ch = fk.set_unw(off, len, to_unw);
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
