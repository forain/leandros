//! Block reservations (lane xfsw4): how many free blocks an operation can take in the worst case,
//! the per-AG floor below which data and inode chunks never allocate, and the reserve pool.
//!
//! Rule (design xfsrw-wiring 3.5): no `NoSpace` after the first change of a transaction. The
//! operation asks for its worst case in `XLog::trans_alloc_blocks`; a full disk answers `NoSpace`
//! there, on a transaction that has changed nothing. Every function below is a sum of named parts,
//! the way Linux writes XFS_*_SPACE_RES: the blocks of the object itself, the blocks the block map
//! tree can need for its new extents (`bmbt_grow`), and the blocks the free-space and reverse-map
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
use xfs_core::allocfmt::Tree;
use xfs_core::feature::*;
use xfs_core::inode::*;
use xfs_core::inofmt::*;
use xfs_core::util::*;

/// Size of the reserve pool: blocks that only operations which give space back (`Resv::Pool`) may
/// use (design 3.5 item 4). A small filesystem keeps a sixteenth of itself.
pub fn pool_blocks(sb: &xfs_core::sb::Superblock) -> u64 {
    1024u64.min(sb.dblocks / 16)
}

/// Heights (number of levels) of the trees of every AG, the most of any AG.
#[derive(Debug, Clone, Copy, Default)]
pub struct AgLv {
    pub bno: u32,
    pub cnt: u32,
    pub rmap: u32,
    pub ino: u32,
    pub fino: u32,
}

const AGF_LEVELS: usize = 28;
const AGF_RMAPBLKS_OFF: usize = 80;

fn sector<D: LogDev>(xl: &XLog<D>, daddr: u64) -> Result<[u8; 512]> {
    let mut b = [0u8; 512];
    xl.read_cached(daddr, &mut b)?;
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

impl<D: LogDev> XLog<D> {
    /// Free blocks of AG `agno` an allocation for a file, a directory or an inode chunk must leave
    /// untouched: what its reverse-map tree and free-inode tree can still grow to.
    pub fn ag_floor(&self, agno: u32) -> Result<u32> {
        let sb = &self.sb;
        let mut floor = 0u64;
        if sb.features_ro_compat & RO_COMPAT_RMAPBT != 0 {
            let agf = agf_of(self, agno)?;
            // every record of the rmapbt maps at least one block of the AG
            let max = tree_max(self, Tree::Rmap, sb.ag_blocks(agno) as u64);
            floor += max.saturating_sub(be32(&agf, AGF_RMAPBLKS_OFF) as u64);
        }
        if sb.features_ro_compat & RO_COMPAT_FINOBT != 0 {
            let agi = agi_of(self, agno)?;
            // one record per chunk of 64 inodes
            let chunks = (sb.ag_blocks(agno) as u64 * sb.inopblock as u64).div_ceil(64);
            let max = tree_max(self, Tree::Fino, chunks);
            let used = if sb.features_ro_compat & RO_COMPAT_INOBTCNT != 0 { be32(&agi, AGI_FBLOCKS) as u64 } else { be32(&agi, AGI_FREE_LEVEL) as u64 };
            floor += max.saturating_sub(used);
        }
        Ok(floor.min(u32::MAX as u64) as u32)
    }

    /// Free blocks of AG `agno` (the free-space tree's count; the AGFL and the trees' blocks are not).
    pub fn ag_free(&self, agno: u32) -> Result<u32> {
        Ok(be32(&agf_of(self, agno)?, AGF_FREEBLKS))
    }

    /// Free blocks of the filesystem that data, directories and inode chunks may take: per AG what
    /// is free above the floor; for `Resv::Normal` also without the reserve pool.
    pub fn avail_blocks(&self, kind: Resv) -> Result<u64> {
        let mut t = 0u64;
        for ag in 0..self.sb.agcount {
            let free = self.ag_free(ag)? as u64;
            let floor = if self.wr_break & WR_BREAK_NOFLOOR != 0 { 0 } else { self.ag_floor(ag)? as u64 };
            t += free.saturating_sub(floor);
        }
        Ok(if kind == Resv::Normal { t.saturating_sub(pool_blocks(&self.sb)) } else { t })
    }

    /// Heights of the trees: the most of any AG.
    pub fn ag_levels(&self) -> Result<AgLv> {
        let mut lv = AgLv::default();
        for ag in 0..self.sb.agcount {
            let f = agf_of(self, ag)?;
            lv.bno = lv.bno.max(be32(&f, AGF_LEVELS));
            lv.cnt = lv.cnt.max(be32(&f, AGF_LEVELS + 4));
            lv.rmap = lv.rmap.max(be32(&f, AGF_LEVELS + 8));
            let i = agi_of(self, ag)?;
            lv.ino = lv.ino.max(be32(&i, AGI_LEVEL));
            lv.fino = lv.fino.max(be32(&i, AGI_FREE_LEVEL));
        }
        Ok(lv)
    }

    /// Height of the block-map tree of `ino` (0: the extents sit in the inode).
    pub fn fork_height(&self, ino: u64) -> Result<u32> {
        let ip = self.inode_view(ino)?;
        Ok(if ip[5] == FMT_BTREE { be16(&ip, DINODE_CORE_SIZE) as u32 } else { 0 })
    }
}

/// Blocks a block-map tree of height `h` can need when `k` extents are added to it: every insert
/// may split each level and add a level (h + 1), and the new leaves (each holds at least half of a
/// block's records) and the entries pointing at them need blocks too.
pub fn bmbt_grow<D: LogDev>(xl: &XLog<D>, h: u32, k: u64) -> u64 {
    let mn = ((xl.sb.blocksize as u64).saturating_sub(72) / 16 / 2).max(1);
    h as u64 + 1 + calc_size(k, mn, mn)
}

/// Blocks the free-space trees (by block number and by size), the reverse-map tree and the AGFL
/// can take for `k` allocations or frees: each makes at most two records in each free-space tree
/// and one in the reverse-map tree, the trees split as far as their height and by the new records,
/// each grows a level at most once, and the AGFL's length grows by two blocks per level.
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

/// Blocks of a new directory entry: the directory grows by a data block, and the first growth past
/// one block makes the leaf and free-index blocks too (the leaf form's three kinds of block), and
/// their extents go into the block map.
pub fn dir_enter<D: LogDev>(xl: &XLog<D>, lv: &AgLv, dp: u64) -> Result<u64> {
    const DIR_BLOCKS: u64 = 3;
    Ok(DIR_BLOCKS + bmbt_grow(xl, xl.fork_height(dp)?, DIR_BLOCKS) + allocfree(xl, lv, DIR_BLOCKS))
}

/// Blocks a removed directory entry can need: a freed block in the middle of the directory splits
/// an extent in two, and the free of the block.
pub fn dir_remove<D: LogDev>(xl: &XLog<D>, lv: &AgLv, dp: u64) -> Result<u64> {
    Ok(bmbt_grow(xl, xl.fork_height(dp)?, 2) + allocfree(xl, lv, 1))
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

/// unlink and rmdir: the entry goes. Uses the pool.
pub fn unlink<D: LogDev>(xl: &XLog<D>, dp: u64) -> Result<u64> {
    let lv = xl.ag_levels()?;
    dir_remove(xl, &lv, dp)
}

/// rename: the old entry goes, the new one comes; a replaced target's entry goes too (its inode is
/// only put on the unlinked list). A directory that moves changes its ".." entry in place.
pub fn rename<D: LogDev>(xl: &XLog<D>, odp: u64, ndp: u64) -> Result<u64> {
    let lv = xl.ag_levels()?;
    Ok(dir_remove(xl, &lv, odp)? + dir_remove(xl, &lv, ndp)? + dir_enter(xl, &lv, ndp)?)
}

/// First transaction of `inactivate`: `nexts` extents of the data fork are freed. Uses the pool.
pub fn inactivate_blocks<D: LogDev>(xl: &XLog<D>, ino: u64, nexts: u64) -> Result<u64> {
    let lv = xl.ag_levels()?;
    Ok(bmbt_grow(xl, xl.fork_height(ino)?, 1) + allocfree(xl, &lv, nexts.max(1)))
}

/// Last transaction of `inactivate`: the inode goes back to the free ones. Uses the pool.
pub fn inactivate_inode<D: LogDev>(xl: &XLog<D>) -> Result<u64> {
    let lv = xl.ag_levels()?;
    Ok(ifree(xl, &lv))
}

/// Setting an extended attribute: `new_blocks` blocks of leaf and remote values, in at most `nexts`
/// new extents of the attribute fork (which stays in the inode: height 0).
pub fn attr_set<D: LogDev>(xl: &XLog<D>, new_blocks: u64, nexts: u64) -> Result<u64> {
    let lv = xl.ag_levels()?;
    Ok(new_blocks + bmbt_grow(xl, 0, nexts) + allocfree(xl, &lv, nexts.max(1)))
}

/// Removing an extended attribute: the blocks of the leaf or the value go, and freeing may split.
/// Uses the pool.
pub fn attr_remove<D: LogDev>(xl: &XLog<D>, freed_exts: u64) -> Result<u64> {
    let lv = xl.ag_levels()?;
    Ok(bmbt_grow(xl, 0, 2) + allocfree(xl, &lv, freed_exts.max(1)))
}

/// Mapping `nblocks` new blocks of file data (written or unwritten). Worst case they come in
/// `nblocks` extents of one block each (a fragmented disk): the block-map tree and the free-space
/// and reverse-map trees then grow by that many records.
pub fn data_map<D: LogDev>(xl: &XLog<D>, ino: u64, nblocks: u64) -> Result<u64> {
    let lv = xl.ag_levels()?;
    Ok(nblocks + bmbt_grow(xl, xl.fork_height(ino)?, nblocks) + allocfree(xl, &lv, nblocks.max(1)))
}

/// Converting `nexts` ranges between unwritten and written: each can split its extent in two
/// (two more records of the block map and of the reverse-map tree).
pub fn data_convert<D: LogDev>(xl: &XLog<D>, ino: u64, nexts: u64) -> Result<u64> {
    let lv = xl.ag_levels()?;
    Ok(bmbt_grow(xl, xl.fork_height(ino)?, 2 * nexts) + allocfree(xl, &lv, 2 * nexts.max(1)))
}

/// Unmapping (truncate, punch) `nexts` extents of a file: a range in the middle of an extent splits
/// it, and every freed extent is a free. Uses the pool.
pub fn data_unmap<D: LogDev>(xl: &XLog<D>, ino: u64, nexts: u64) -> Result<u64> {
    let lv = xl.ag_levels()?;
    Ok(bmbt_grow(xl, xl.fork_height(ino)?, nexts + 1) + allocfree(xl, &lv, nexts + 1))
}
