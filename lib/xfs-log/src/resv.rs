//! Block reservations (lane xfsw4): how many free blocks an operation can take in the worst case,
//! the per-AG floor below which data and inode chunks never allocate, and the reserve pool.
//!
//! Rule (design xfsrw-wiring 3.5): no `NoSpace` after the first change of a transaction. The
//! operation asks for its worst case in `XLog::trans_alloc_blocks`; a full disk answers `NoSpace`
//! there, on a transaction that has changed nothing. Every function below is a sum of named parts,
//! the way Linux writes XFS_*_SPACE_RES: the blocks of the object itself, the blocks the block map
//! tree can need for its new extents (`bmbt_need`), and the blocks the free-space and reverse-map
//! trees and the AGFL can take for the allocations and frees of the operation (`allocfree`).
//! The tests (tests/space.rs) check every operation against its number: the free space it really
//! used must not exceed it, on a full disk, a fragmented one and one with a full AG.
//!
//! Floor. Linux keeps back for every AG what its reverse-map tree and free-inode tree can still
//! grow to (a fuller image failed to mount on Linux with EIO: tests/xfs/README.md). `ag_floor` is
//! the same number from the AG's geometry: the trees' worst-case size minus what they hold now.
//! Allocations for files, directories and inode chunks leave it free; the trees' own blocks (the
//! AGFL refill and the inode-tree blocks) may use it.
use crate::space::*;
use crate::write::*;
use crate::*;
use xfs_core::allocfmt::{agfl_min_free, Tree};
use xfs_core::btree::SBLOCK_HDR_SIZE;
use xfs_core::feature::*;
use xfs_core::inode::*;
use xfs_core::inofmt::*;
use xfs_core::util::*;

/// Size of the reserve pool: blocks that only `Resv::Pool` and `Resv::Free` may use (design 3.5
/// item 4: conversion of written data, and operations that give space back). A small filesystem
/// keeps a sixteenth of itself.
pub fn pool_blocks(sb: &xfs_core::sb::Superblock) -> u64 {
    1024u64.min(sb.dblocks / 16)
}

/// Heights (number of levels) the trees of an AG can reach.
#[derive(Debug, Clone, Copy, Default)]
pub struct AgLv {
    pub bno: u32,
    pub cnt: u32,
    pub rmap: u32,
    pub ino: u32,
    pub fino: u32,
}

/// Frees of one chain that count: every free gives at least a block back, and the later
/// transactions of the chain can use it (after a log force), so what a long chain needs at any
/// moment does not grow with its length. Without the limit a file of 30000 extents could never be
/// removed from a full disk.
const MAX_FREES: u64 = 64;

const AGF_RMAPBLKS_OFF: usize = 80;
const AGF_REFCBLKS_OFF: usize = 84;

fn sector<D: LogDev>(xl: &XLog<D>, daddr: u64) -> Result<[u8; 512]> {
    let mut b = [0u8; 512];
    // the AG headers are asked for by every reservation: no device read when they are cached
    if !xl.cached_sector(daddr, &mut b) {
        xl.read_cached(daddr, &mut b)?;
    }
    Ok(b)
}

fn agf_of<D: LogDev>(xl: &XLog<D>, agno: u32) -> Result<[u8; 512]> {
    let b = sector(xl, xl.sb.agb_daddr(agno, 0) + 1)?;
    if be32(&b, 0) != xfs_core::ag::AGF_MAGIC || be32(&b, 8) != agno {
        return Err(LogError::Corrupt("agf"));
    }
    Ok(b)
}
fn agi_of<D: LogDev>(xl: &XLog<D>, agno: u32) -> Result<[u8; 512]> {
    // the AGI is the third sector of the AG
    let b = sector(xl, xl.sb.agb_daddr(agno, 0) + 2)?;
    if be32(&b, 0) != xfs_core::ag::AGI_MAGIC || be32(&b, 8) != agno {
        return Err(LogError::Corrupt("agi"));
    }
    Ok(b)
}

/// Blocks of a btree of at most `n` records whose blocks hold at least `mnl` (leaf) and `mnn`
/// (node) entries: the leaves plus every level above them.
pub fn calc_size(mut n: u64, mnl: u64, mnn: u64) -> u64 {
    let (mnl, mnn) = (mnl.max(1), mnn.max(1));
    let mut len = n.div_ceil(mnl);
    let mut tot = len;
    n = len;
    while n > 1 {
        len = n.div_ceil(mnn);
        tot += len;
        n = len;
    }
    tot
}

/// Blocks of tree `t` at its worst case for `n` records.
fn tree_max<D: LogDev>(xl: &XLog<D>, t: Tree, n: u64) -> u64 {
    let bs = xl.sb.blocksize as usize;
    calc_size(n, t.min_leaf(bs) as u64, t.min_node(bs) as u64)
}

/// Levels of tree `t` at its worst case for `n` records.
fn tree_levels<D: LogDev>(xl: &XLog<D>, t: Tree, n: u64) -> u32 {
    let bs = xl.sb.blocksize as usize;
    let mut c = n.div_ceil(t.min_leaf(bs).max(1) as u64);
    let mut lv = 1;
    while c > 1 {
        c = c.div_ceil(t.min_node(bs).max(2) as u64);
        lv += 1;
    }
    lv
}

impl<D: LogDev> XLog<D> {
    /// Blocks of AG `agno` that can ever change owner: not those of the internal log.
    fn ag_usable(&self, agno: u32) -> u64 {
        let sb = &self.sb;
        let log = if sb.logstart != 0 && sb.fsb_agno(sb.logstart) == agno { sb.logblocks as u64 } else { 0 };
        (sb.ag_blocks(agno) as u64).saturating_sub(log)
    }

    /// Free blocks of AG `agno` an allocation for a file, a directory or an inode chunk must leave
    /// untouched: what its reverse-map tree, its reference-count tree and its free-inode tree can
    /// still grow to. The same number as Linux keeps back (pinned by tests/xfs/xfsspace-test.sh
    /// against statfs): with less free, Linux warns at mount and a log recovery can fail.
    pub fn ag_floor(&self, agno: u32) -> Result<u32> {
        let sb = &self.sb;
        let blocks = self.ag_usable(agno);
        let mut floor = 0u64;
        if sb.features_ro_compat & (RO_COMPAT_RMAPBT | RO_COMPAT_REFLINK) != 0 {
            let agf = agf_of(self, agno)?;
            if sb.features_ro_compat & RO_COMPAT_RMAPBT != 0 {
                // every record of the rmapbt maps at least one block of the AG
                floor += tree_max(self, Tree::Rmap, blocks).saturating_sub(be32(&agf, AGF_RMAPBLKS_OFF) as u64);
            }
            if sb.features_ro_compat & RO_COMPAT_REFLINK != 0 {
                // records of 12 bytes, node entries of 4 + 4; we never share a block, but Linux
                // reserves for the tree on every mount of a filesystem with the feature
                let room = (sb.blocksize as u64).saturating_sub(SBLOCK_HDR_SIZE as u64);
                floor += calc_size(blocks, room / 12 / 2, room / 8 / 2).saturating_sub(be32(&agf, AGF_REFCBLKS_OFF) as u64);
            }
        }
        if sb.features_ro_compat & RO_COMPAT_FINOBT != 0 {
            let agi = agi_of(self, agno)?;
            // one record per chunk of 64 inodes
            let max = tree_max(self, Tree::Fino, blocks * sb.inopblock as u64 / 64);
            let used = if sb.features_ro_compat & RO_COMPAT_INOBTCNT != 0 { be32(&agi, AGI_FBLOCKS) as u64 } else { be32(&agi, AGI_FREE_LEVEL) as u64 };
            floor += max.saturating_sub(used);
        }
        Ok(floor.min(u32::MAX as u64) as u32)
    }

    /// The least an AG keeps even from operations that free space: one more record of the
    /// free-inode tree (see `fino_reserve`).
    fn ag_small_floor(&self, agno: u32) -> Result<u32> {
        if self.sb.features_ro_compat & RO_COMPAT_FINOBT == 0 {
            return Ok(0);
        }
        Ok(be32(&agi_of(self, agno)?, AGI_FREE_LEVEL) + 1)
    }

    /// Free blocks of AG `agno` (the free-space tree's count; the AGFL and the trees' blocks are not).
    pub fn ag_free(&self, agno: u32) -> Result<u32> {
        Ok(be32(&agf_of(self, agno)?, AGF_FREEBLKS))
    }

    /// Blocks the next change in AG `agno` moves to its AGFL.
    pub(crate) fn agfl_short(&self, agno: u32) -> Result<u32> {
        let f = agf_of(self, agno)?;
        let lv = [be32(&f, AGF_LEVEL), be32(&f, AGF_LEVEL + 4), be32(&f, AGF_LEVEL + 8)];
        Ok((agfl_min_free(&self.sb, lv) as u32).saturating_sub(be32(&f, AGF_FLCOUNT)))
    }

    fn ag_avail(&self, agno: u32, kind: Resv) -> Result<u64> {
        // blocks the AGFL will take first are not there for anything else
        let free = (self.ag_free(agno)? as u64).saturating_sub(self.agfl_short(agno)? as u64);
        let floor = if self.wr_break & WR_BREAK_NOFLOOR != 0 {
            0
        } else if kind == Resv::Free {
            self.ag_small_floor(agno)?
        } else {
            self.ag_floor(agno)?
        };
        Ok(free.saturating_sub(floor as u64))
    }

    /// Free blocks of the filesystem that data, directories and inode chunks may take: per AG what
    /// is free above the floor; for `Resv::Normal` also without the reserve pool. `Resv::Free`
    /// (operations that give space back) counts the floors too.
    pub fn avail_blocks(&self, kind: Resv) -> Result<u64> {
        let mut t = 0u64;
        for ag in 0..self.sb.agcount {
            t += self.ag_avail(ag, kind)?;
        }
        Ok(if kind == Resv::Normal { t.saturating_sub(pool_blocks(&self.sb).max(self.set_aside)) } else { t })
    }

    /// Whether `avail_blocks(kind)` is at least `want`; looks at no more AGs than it must, and
    /// leaves their headers in the cache.
    pub(crate) fn avail_at_least(&mut self, kind: Resv, want: u64) -> Result<bool> {
        let want = if kind == Resv::Normal { want.saturating_add(pool_blocks(&self.sb).max(self.set_aside)) } else { want };
        let mut t = 0u64;
        for ag in 0..self.sb.agcount {
            self.load_ag_headers(ag)?;
            t += self.ag_avail(ag, kind)?;
            if t >= want {
                return Ok(true);
            }
        }
        Ok(t >= want)
    }

    /// Heights the trees of an AG can reach, from the geometry (as Linux sizes its reservations).
    pub fn ag_levels(&self) -> Result<AgLv> {
        let n = self.sb.agblocks as u64;
        let chunks = n * self.sb.inopblock as u64 / 64;
        // two free records have a used block between them
        let free = n.div_ceil(2);
        Ok(AgLv {
            bno: tree_levels(self, Tree::Bno, free),
            cnt: tree_levels(self, Tree::Cnt, free),
            rmap: tree_levels(self, Tree::Rmap, n),
            ino: tree_levels(self, Tree::Ino, chunks),
            fino: tree_levels(self, Tree::Fino, chunks),
        })
    }
}

/// Blocks the block-map tree of a fork of height `h` can need when `k` neighbouring extents are
/// added to it: for a new file (a remote symlink). For one that has a tree use `bmbt_need`.
pub fn bmbt_grow<D: LogDev>(xl: &XLog<D>, h: u32, k: u64) -> u64 {
    let mn = ((xl.sb.blocksize as u64).saturating_sub(BM_HDR as u64) / 16 / 2).max(1);
    h as u64 + 1 + calc_size(k, mn, mn)
}

/// Blocks the block-map tree of the data fork of `ino` can need when `k` extents are added to it.
/// The extents can fall into different full blocks, so every block of the tree may split once (but
/// no more than `k` of a level); blocks made by a split are half empty, so further splits take
/// half a block of new entries each; and the tree may grow a level. While everything still fits
/// the inode: none.
pub fn bmbt_need<D: LogDev>(xl: &XLog<D>, ino: u64, k: u64) -> Result<u64> {
    let ip = xl.inode_view(ino)?;
    let cap = if ip[82] != 0 { ip[82] as usize * 8 } else { ip.len() - DINODE_CORE_SIZE };
    let fk = if ip[5] == FMT_EXTENTS || ip[5] == FMT_BTREE { load_ro(xl, ino)?.0 } else { Fork::default() };
    Ok(fork_need(xl, &fk, cap, k))
}

/// `bmbt_need` for the fork `fk`, which has `cap` bytes in its inode.
pub(crate) fn fork_need<D: LogDev>(xl: &XLog<D>, fk: &Fork, cap: usize, k: u64) -> u64 {
    let maxb = ((xl.sb.blocksize as u64).saturating_sub(BM_HDR as u64) / 16).max(2);
    let n = fk.exts.len() as u64 + k;
    if n * 16 <= cap as u64 {
        return 0;
    }
    if fk.shape.is_empty() {
        // the tree is built from the sorted list, its blocks full
        return calc_size(n, maxb, maxb);
    }
    let first: u64 = fk.shape.iter().map(|l| k.min(l.len() as u64)).sum();
    first + calc_size(k, maxb / 2, maxb / 2) + 1
}

/// Blocks the free-space trees (by block number and by size), the reverse-map tree and the AGFL
/// can take for `k` allocations or frees: each makes at most two records in each free-space tree
/// and one in the reverse-map tree, the trees split as far as their height and by the new records,
/// each grows a level at most once, and the AGFL's length grows by two blocks per level.
///
/// These blocks come from the AGFL, which is refilled from any free block of the AG, the floor
/// included. That is why the count need not assume that every record splits another full block:
/// the reverse-map tree's growth is what the floor is made of, and the free-space trees of an AG
/// with f free blocks hold at most f records, under f / 100 blocks.
pub fn allocfree<D: LogDev>(xl: &XLog<D>, lv: &AgLv, k: u64) -> u64 {
    let rmap_on = xl.sb.features_ro_compat & RO_COMPAT_RMAPBT != 0;
    let bs = xl.sb.blocksize as usize;
    let part = |t: Tree, h: u32, recs: u64| h as u64 + 1 + calc_size(recs, t.min_leaf(bs) as u64, t.min_node(bs) as u64);
    let mut n = part(Tree::Bno, lv.bno, 2 * k) + part(Tree::Cnt, lv.cnt, 2 * k);
    if rmap_on {
        n += part(Tree::Rmap, lv.rmap, 2 * k);
    }
    // three roots may be added, each raises the AGFL's minimum length by 2
    n + 3 + 6
}

/// Most blocks one entry takes from, or gives back to, a directory `dp`: a data block, a free-index
/// block, and in the node form one block per level of the tree (at most a leaf, five levels of nodes
/// and a new root); a directory of one block grows to the leaf form or not at all.
fn dir_blocks<D: LogDev>(xl: &XLog<D>, dp: u64) -> Result<u64> {
    let ip = xl.inode_view(dp)?;
    let one = xfs_core::util::be64(&ip, 56) <= xl.sb.blocksize as u64;
    Ok(if one { 3 } else { 9 })
}

/// Blocks of a new directory entry: the directory's own (`dir_blocks`), and their extents go into the
/// block map.
pub fn dir_enter<D: LogDev>(xl: &XLog<D>, lv: &AgLv, dp: u64) -> Result<u64> {
    let n = dir_blocks(xl, dp)?;
    Ok(n + bmbt_need(xl, dp, n)? + allocfree(xl, lv, n))
}

/// Blocks a removed directory entry can need: a freed block in the middle of the directory splits
/// an extent in two, and the free of the block; the node form can free one per level besides.
pub fn dir_remove<D: LogDev>(xl: &XLog<D>, lv: &AgLv, dp: u64) -> Result<u64> {
    let n = dir_blocks(xl, dp)?.saturating_sub(1);
    Ok(bmbt_need(xl, dp, n)? + allocfree(xl, lv, n))
}

/// Blocks of a new inode: a whole chunk (the inode chunk's blocks) and the records of the chunk in
/// the inode tree and the free-inode tree, which split as far as their height and may add a root,
/// and the chunk's own allocation.
pub fn ialloc<D: LogDev>(xl: &XLog<D>, lv: &AgLv) -> u64 {
    let chunk = (INODES_PER_CHUNK as u64 * xl.sb.inodesize as u64).div_ceil(xl.sb.blocksize as u64);
    let fino = if xl.sb.features_ro_compat & RO_COMPAT_FINOBT != 0 { lv.fino as u64 + 2 } else { 0 };
    chunk + (lv.ino as u64 + 2) + fino + allocfree(xl, lv, 1)
}

/// Blocks to free an inode: the record of a full chunk goes back into the free-inode tree (which
/// may split as far as its height and add a root).
pub fn ifree<D: LogDev>(xl: &XLog<D>, lv: &AgLv) -> u64 {
    let fino = if xl.sb.features_ro_compat & RO_COMPAT_FINOBT != 0 { lv.fino as u64 + 2 } else { 0 };
    fino + lv.ino as u64 + 2 + allocfree(xl, lv, 1)
}

/// create or mkdir: the inode and the entry. (An empty directory is short form: no block.)
pub fn create<D: LogDev>(xl: &XLog<D>, dp: u64) -> Result<u64> {
    let lv = xl.ag_levels()?;
    Ok(ialloc(xl, &lv) + dir_enter(xl, &lv, dp)?)
}

/// link: the entry.
pub fn link<D: LogDev>(xl: &XLog<D>, dp: u64) -> Result<u64> {
    let lv = xl.ag_levels()?;
    dir_enter(xl, &lv, dp)
}

/// unlink and rmdir: the entry goes (`Resv::Free`).
pub fn unlink<D: LogDev>(xl: &XLog<D>, dp: u64) -> Result<u64> {
    let lv = xl.ag_levels()?;
    dir_remove(xl, &lv, dp)
}

/// rename: the old entry goes, the new one comes; a replaced target's entry goes too (its inode is
/// only put on the unlinked list). A directory that moves can outgrow the short form when its new
/// parent's inode number needs 8 bytes: one block.
pub fn rename<D: LogDev>(xl: &XLog<D>, odp: u64, ndp: u64) -> Result<u64> {
    let lv = xl.ag_levels()?;
    Ok(dir_remove(xl, &lv, odp)? + dir_remove(xl, &lv, ndp)? + dir_enter(xl, &lv, ndp)? + 1)
}

/// Transactions of `inactivate` that free a fork of `nexts` extents: the whole block map goes, so
/// it needs no block (`Resv::Free`).
pub fn inactivate_blocks<D: LogDev>(xl: &XLog<D>, _ino: u64, nexts: u64) -> Result<u64> {
    let lv = xl.ag_levels()?;
    Ok(allocfree(xl, &lv, nexts.clamp(1, MAX_FREES)))
}

/// Last transaction of `inactivate`: the inode goes back to the free ones (`Resv::Free`).
pub fn inactivate_inode<D: LogDev>(xl: &XLog<D>) -> Result<u64> {
    let lv = xl.ag_levels()?;
    Ok(ifree(xl, &lv))
}

/// Setting an extended attribute: `new_blocks` blocks of leaf and remote values, in at most `nexts`
/// new extents of the attribute fork (which stays in the inode: no tree).
pub fn attr_set<D: LogDev>(xl: &XLog<D>, new_blocks: u64, nexts: u64) -> Result<u64> {
    let lv = xl.ag_levels()?;
    Ok(new_blocks + allocfree(xl, &lv, nexts.max(1)))
}

/// Removing an extended attribute: the blocks of the leaf or the value go, and freeing may split.
/// `Resv::Free`.
pub fn attr_remove<D: LogDev>(xl: &XLog<D>, freed_exts: u64) -> Result<u64> {
    let lv = xl.ag_levels()?;
    Ok(allocfree(xl, &lv, freed_exts.clamp(1, MAX_FREES)))
}

/// Mapping `nblocks` new blocks of file data (written or unwritten). Worst case they come in
/// `nblocks` extents of one block each (a fragmented disk): the block-map tree and the free-space
/// and reverse-map trees then grow by that many records.
pub fn data_map<D: LogDev>(xl: &XLog<D>, ino: u64, nblocks: u64) -> Result<u64> {
    data_map_exts(xl, ino, nblocks, nblocks)
}

/// `data_map` for a transaction that makes at most `nexts` extents.
pub fn data_map_exts<D: LogDev>(xl: &XLog<D>, ino: u64, nblocks: u64, nexts: u64) -> Result<u64> {
    let lv = xl.ag_levels()?;
    let k = nexts.min(nblocks);
    Ok(nblocks + bmbt_need(xl, ino, k)? + allocfree(xl, &lv, k.max(1)))
}

/// What the later conversion of `nblocks` dirty blocks of `ino` can take from the free space, in however
/// many transactions: every block can be a range of its own (two more records each).
pub fn convert_aside<D: LogDev>(xl: &XLog<D>, ino: u64, nblocks: u64) -> Result<u64> {
    bmbt_need(xl, ino, 2 * nblocks)
}

/// What one conversion step must find free on top of that, whatever came before it: a step that is
/// refused is retried with fewer ranges, down to one.
pub fn convert_step_min<D: LogDev>(xl: &XLog<D>) -> Result<u64> {
    let lv = xl.ag_levels()?;
    const TREE_STEP: u64 = 3 * 5 + 3; // bmbt_need of two records in a tree of five levels
    Ok(TREE_STEP + allocfree(xl, &lv, 64))
}

/// Converting `nexts` ranges between unwritten and written: each can split its extent in two
/// (two more records of the block map and of the reverse-map tree).
pub fn data_convert<D: LogDev>(xl: &XLog<D>, ino: u64, nexts: u64) -> Result<u64> {
    let lv = xl.ag_levels()?;
    Ok(bmbt_need(xl, ino, 2 * nexts)? + allocfree(xl, &lv, 2 * nexts.max(1)))
}

/// Unmapping (truncate, punch) one range that covers `nexts` extents of a file: a range in the
/// middle of an extent splits it (one extent more), and every freed extent is a free
/// (`Resv::Free`).
pub fn data_unmap<D: LogDev>(xl: &XLog<D>, ino: u64, nexts: u64) -> Result<u64> {
    let lv = xl.ag_levels()?;
    Ok(bmbt_need(xl, ino, 1)? + allocfree(xl, &lv, (nexts + 1).min(MAX_FREES)))
}
