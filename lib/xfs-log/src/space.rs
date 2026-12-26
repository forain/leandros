//! Space allocation inside log transactions (lane xfsalloc): the free-space btrees (bnobt keyed by
//! start block, cntbt by length) kept consistent with each other, the AGFL fixup, reverse-mapping
//! (rmapbt) updates, AG selection with trylock, and the AGF counters. The deferred-operation
//! framework and the EFI/EFD and RUI/RUD intents are in `defer.rs`.
//!
//! Written from the public XFS book (allocation groups, free space and reverse-mapping btrees,
//! journaling_log intents) and from `xfs_db` dumps of images the Linux tools made. No Linux or
//! xfsprogs source was read. The oracle is Linux: `xfs_repair -n` must be clean after our
//! transactions and Linux must replay our logs (tests/xfs/xfstrans-test.sh).
//!
//! Model. Every call works through `Alloc`, a pair of the log (buffer cache, CIL) and the running
//! transaction. Blocks are read as copies, edited, and stored back by logging only the bytes that
//! changed; a block taken into use is logged whole. AGF fields are edited in place, 4 bytes at a
//! time. Per AG one transaction at a time (the AGF lock): `alloc_vextent` tries the preferred AG
//! and the others with trylock first.
//!
//! Counters. `agf_freeblks` counts the blocks in the two free space trees' records; `flcount`
//! the AGFL; `btreeblks` the non-root blocks of the bnobt, cntbt and rmapbt; `rmap_blocks` every rmapbt
//! block including the root (derived: dumps of fresh and aged images). The superblock's lazy
//! counter is the sum freeblks + flcount + btreeblks, synced at unmount (`XLog::sync_sb_counters`).
use crate::defer::*;
use crate::*;
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;
use core::cmp::Ordering;
use xfs_core::ag::*;
use xfs_core::allocfmt::*;
use xfs_core::sb::{Superblock, NULLAGBLOCK};
use xfs_core::util::*;

use crate::write::*;

/// Buffer type tags (blf_flags bits 11..): btree block, AGFL. Same numbering as `BLFT_AGF`.
pub const BLFT_BTREE: u16 = 4;
pub const BLFT_AGFL: u16 = 6;

const AGF_ROOT: usize = 16;
pub(crate) const AGF_LEVEL: usize = 28;
const AGF_FLFIRST: usize = 40;
const AGF_FLLAST: usize = 44;
pub(crate) const AGF_FLCOUNT: usize = 48;
pub(crate) const AGF_FREEBLKS: usize = 52;
const AGF_LONGEST: usize = 56;
const AGF_BTREEBLKS: usize = 60;
const AGF_RMAPBLKS: usize = 80;
pub(crate) const AGF_REFCBLKS: usize = 84;
pub(crate) const AGF_REFC_ROOT: usize = 88;
pub(crate) const AGF_REFC_LEVEL: usize = 92;

/// Who an allocated extent belongs to, for the rmapbt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Owner {
    /// AG metadata (AGFL, btree blocks): owner OWN_AG, offset 0.
    Ag,
    /// A file's fork: inode, file offset in blocks, flag bits (RMAP_UNWRITTEN, RMAP_ATTR_FORK).
    File { ino: u64, off: u64, flags: u64 },
    /// No rmap record (the caller maintains it, or the fs has no rmapbt).
    None,
}

impl Owner {
    /// (owner, packed offset) as stored in the rmapbt.
    pub fn parts(&self) -> Option<(u64, u64)> {
        match *self {
            Owner::Ag => Some((OWN_AG, 0)),
            Owner::File { ino, off, flags } => Some((ino, rmap_pack(off, flags))),
            Owner::None => None,
        }
    }
}

/// An allocation request within one or more AGs.
#[derive(Debug, Clone, Copy)]
pub struct Req {
    pub minlen: u32,
    pub maxlen: u32,
    /// Preferred AG block (an allocation near it, or exactly at it with `exact`).
    pub near: Option<u32>,
    pub exact: bool,
    pub owner: Owner,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Extent {
    pub agno: u32,
    pub agbno: u32,
    pub len: u32,
}

struct Step {
    agbno: u32,
    b: Vec<u8>,
    /// Child chosen (node) or lower-bound position (leaf).
    idx: usize,
}

/// The log and the running transaction an allocation works in.
pub struct Alloc<'a, D: LogDev> {
    pub xl: &'a mut XLog<D>,
    pub tp: &'a mut Txn,
}

fn rec_start(r: &[u8]) -> u32 {
    be32(r, 0)
}
fn rec_len(r: &[u8]) -> u32 {
    be32(r, 4)
}

impl<'a, D: LogDev> Alloc<'a, D> {
    pub fn new(xl: &'a mut XLog<D>, tp: &'a mut Txn) -> Self {
        Alloc { xl, tp }
    }

    fn bb(&self) -> u32 {
        self.xl.sb.blocksize / 512
    }
    fn agf_d(&self, agno: u32) -> u64 {
        self.xl.sb.agb_daddr(agno, 0) + 1
    }
    fn agfl_d(&self, agno: u32) -> u64 {
        self.xl.sb.agb_daddr(agno, 0) + 3
    }

    // ---- AGF and AGFL ----

    pub fn agf_get(&mut self, agno: u32, off: usize) -> Result<u32> {
        let d = self.agf_d(agno);
        let b = self.xl.buf_get(self.tp, d, 1, BLFT_AGF)?;
        if be32(b, 0) != AGF_MAGIC || be32(b, 8) != agno {
            return Err(LogError::Corrupt("agf"));
        }
        Ok(be32(b, off))
    }
    pub(crate) fn agf_set(&mut self, agno: u32, off: usize, v: u32) -> Result<()> {
        let d = self.agf_d(agno);
        let b = self.xl.buf_get(self.tp, d, 1, BLFT_AGF)?;
        b[off..off + 4].copy_from_slice(&v.to_be_bytes());
        self.xl.log_buf(self.tp, d, off, 4)
    }
    pub(crate) fn agf_add(&mut self, agno: u32, off: usize, delta: i64) -> Result<()> {
        let v = self.agf_get(agno, off)? as i64 + delta;
        if v < 0 || v > u32::MAX as i64 {
            return Err(LogError::Corrupt("agf counter range"));
        }
        self.agf_set(agno, off, v as u32)
    }
    fn agfl_get(&mut self, agno: u32, i: usize) -> Result<u32> {
        if i >= self.agfl_n() {
            return Err(LogError::Corrupt("AGFL index"));
        }
        let d = self.agfl_d(agno);
        let b = self.xl.buf_get(self.tp, d, 1, BLFT_AGFL)?;
        if be32(b, 0) != AGFL_MAGIC {
            return Err(LogError::Corrupt("agfl"));
        }
        Ok(be32(b, agfl_slot_off(i)))
    }
    fn agfl_set(&mut self, agno: u32, i: usize, v: u32) -> Result<()> {
        if i >= self.agfl_n() {
            return Err(LogError::Corrupt("AGFL index"));
        }
        let d = self.agfl_d(agno);
        let b = self.xl.buf_get(self.tp, d, 1, BLFT_AGFL)?;
        let o = agfl_slot_off(i);
        b[o..o + 4].copy_from_slice(&v.to_be_bytes());
        self.xl.log_buf(self.tp, d, o, 4)
    }
    fn agfl_n(&self) -> usize {
        agfl_size(&self.xl.sb)
    }

    /// Blocks at the start of an AG that hold its four header sectors.
    fn ag_hdr_blocks(&self) -> u32 {
        (4 * 512u32).div_ceil(self.xl.sb.blocksize)
    }

    /// Take the oldest block off the AGFL.
    fn agfl_pop(&mut self, agno: u32) -> Result<u32> {
        let cnt = self.agf_get(agno, AGF_FLCOUNT)?;
        if cnt == 0 {
            return Err(LogError::Corrupt("AGFL empty"));
        }
        let first = self.agf_get(agno, AGF_FLFIRST)? as usize;
        let blk = self.agfl_get(agno, first)?;
        if blk < self.ag_hdr_blocks() || blk >= self.xl.sb.ag_blocks(agno) {
            return Err(LogError::Corrupt("AGFL block outside the AG"));
        }
        self.agf_set(agno, AGF_FLFIRST, ((first + 1) % self.agfl_n()) as u32)?;
        self.agf_set(agno, AGF_FLCOUNT, cnt - 1)?;
        Ok(blk)
    }
    /// Append a block to the AGFL.
    fn agfl_push(&mut self, agno: u32, blk: u32) -> Result<()> {
        let cnt = self.agf_get(agno, AGF_FLCOUNT)? as usize;
        if cnt + 1 >= self.agfl_n() {
            return Err(LogError::Corrupt("AGFL full"));
        }
        let last = (self.agf_get(agno, AGF_FLLAST)? as usize + 1) % self.agfl_n();
        self.agfl_set(agno, last, blk)?;
        self.agf_set(agno, AGF_FLLAST, last as u32)?;
        self.agf_set(agno, AGF_FLCOUNT, cnt as u32 + 1)
    }

    // ---- btree blocks ----

    fn root_info(&mut self, agno: u32, t: Tree) -> Result<(u32, u32)> {
        if matches!(t, Tree::Ino | Tree::Fino) {
            return self.agi_root_info(agno, t);
        }
        if t == Tree::Refc {
            return Ok((self.agf_get(agno, AGF_REFC_ROOT)?, self.agf_get(agno, AGF_REFC_LEVEL)?));
        }
        let r = self.agf_get(agno, AGF_ROOT + 4 * t.idx())?;
        let l = self.agf_get(agno, AGF_LEVEL + 4 * t.idx())?;
        Ok((r, l))
    }

    pub(crate) fn load(&mut self, agno: u32, t: Tree, agbno: u32) -> Result<Vec<u8>> {
        if agbno < self.ag_hdr_blocks() || agbno >= self.xl.sb.ag_blocks(agno) {
            return Err(LogError::Corrupt("btree block outside the AG"));
        }
        let d = self.xl.sb.agb_daddr(agno, agbno);
        let bb = self.bb();
        let b = try_bytes(self.xl.buf_get(self.tp, d, bb, BLFT_BTREE)?)?;
        if be32(&b, 0) != t.magic() || be64(&b, H_BLKNO) != d || be32(&b, H_OWNER) != agno {
            return Err(LogError::Corrupt("btree block header"));
        }
        if numrecs(&b) > max_entries(t, &b) {
            return Err(LogError::Corrupt("btree numrecs"));
        }
        Ok(b)
    }

    /// Write `new` over the cached block, logging only the bytes that changed.
    fn store(&mut self, agno: u32, agbno: u32, new: &[u8]) -> Result<()> {
        let d = self.xl.sb.agb_daddr(agno, agbno);
        let bb = self.bb();
        let cur = self.xl.buf_get(self.tp, d, bb, BLFT_BTREE)?;
        let first = cur.iter().zip(new).position(|(a, b)| a != b);
        let last = cur.iter().zip(new).rposition(|(a, b)| a != b);
        if let (Some(f), Some(l)) = (first, last) {
            cur[f..=l].copy_from_slice(&new[f..=l]);
            self.xl.log_buf(self.tp, d, f, l - f + 1)?;
        }
        Ok(())
    }

    /// Write a block that was just taken into use: all of it is logged.
    fn store_new(&mut self, agno: u32, agbno: u32, new: &[u8]) -> Result<()> {
        let d = self.xl.sb.agb_daddr(agno, agbno);
        let bb = self.bb();
        let cur = self.xl.buf_get_new(self.tp, d, bb, BLFT_BTREE)?;
        cur.copy_from_slice(new);
        let n = new.len();
        self.xl.log_buf(self.tp, d, 0, n)
    }

    /// A block for a tree, from the AGFL.
    fn get_block(&mut self, agno: u32, t: Tree) -> Result<u32> {
        if matches!(t, Tree::Ino | Tree::Fino) {
            return self.ino_get_block(agno, t);
        }
        if t == Tree::Refc {
            return self.refc_get_block(agno);
        }
        let blk = self.agfl_pop(agno)?;
        self.agf_add(agno, AGF_BTREEBLKS, 1)?;
        if t == Tree::Rmap {
            self.agf_add(agno, AGF_RMAPBLKS, 1)?;
        }
        Ok(blk)
    }

    /// A tree block that is no longer needed goes back on the AGFL, and its buffer is cancelled.
    fn free_block(&mut self, agno: u32, t: Tree, agbno: u32) -> Result<()> {
        if matches!(t, Tree::Ino | Tree::Fino) {
            return self.ino_free_block(agno, t, agbno);
        }
        if t == Tree::Refc {
            return self.refc_free_block(agno, agbno);
        }
        self.agfl_push(agno, agbno)?;
        self.agf_add(agno, AGF_BTREEBLKS, -1)?;
        if t == Tree::Rmap {
            self.agf_add(agno, AGF_RMAPBLKS, -1)?;
        }
        let d = self.xl.sb.agb_daddr(agno, agbno);
        let bb = self.bb();
        self.xl.buf_inval(self.tp, d, bb, BLFT_BTREE)
    }

    fn path_to(&mut self, agno: u32, t: Tree, probe: &[u8]) -> Result<Vec<Step>> {
        let (root, levels) = self.root_info(agno, t)?;
        if levels == 0 || root == 0 || root == NULLAGBLOCK || levels > 12 {
            return Err(LogError::Corrupt("btree root"));
        }
        let mut steps = try_with_cap(levels as usize)?;
        let mut cur = root;
        for lvl in (0..levels).rev() {
            let b = self.load(agno, t, cur)?;
            if level(&b) as u32 != lvl {
                return Err(LogError::Corrupt("btree level"));
            }
            let n = numrecs(&b);
            if lvl == 0 {
                let mut p = 0;
                while p < n && t.cmp_low(&t.lowkey_arr(rec_at(t, &b, p)), probe) == Ordering::Less {
                    p += 1;
                }
                try_push(&mut steps, Step { agbno: cur, b, idx: p })?;
            } else {
                if n == 0 {
                    return Err(LogError::Corrupt("empty btree node"));
                }
                let mut i = 0;
                for k in 0..n {
                    if t.cmp_low(key_at(t, &b, k), probe) != Ordering::Greater {
                        i = k;
                    } else {
                        break;
                    }
                }
                let child = ptr_at(t, &b, i);
                try_push(&mut steps, Step { agbno: cur, b, idx: i })?;
                cur = child;
            }
        }
        Ok(steps)
    }

    /// Make the ancestors' entries for `steps[lvl]` equal to what the block now describes.
    fn fix_up(&mut self, agno: u32, t: Tree, steps: &mut [Step], lvl: usize) -> Result<()> {
        let mut l = lvl;
        while l > 0 {
            let e = node_entry_for(t, &steps[l].b);
            let idx = steps[l - 1].idx;
            if key_at(t, &steps[l - 1].b, idx) == &e[..] {
                break;
            }
            let mut en = entry_get(t, &steps[l - 1].b, idx);
            en.data = e;
            entry_set(t, &mut steps[l - 1].b, idx, &en);
            let (a, b) = (steps[l - 1].agbno, steps[l - 1].b.clone());
            self.store(agno, a, &b)?;
            l -= 1;
        }
        Ok(())
    }

    fn set_root(&mut self, agno: u32, t: Tree, root: u32, levels: u32) -> Result<()> {
        if matches!(t, Tree::Ino | Tree::Fino) {
            return self.agi_set_root(agno, t, root, levels);
        }
        if t == Tree::Refc {
            self.agf_set(agno, AGF_REFC_ROOT, root)?;
            return self.agf_set(agno, AGF_REFC_LEVEL, levels);
        }
        self.agf_set(agno, AGF_ROOT + 4 * t.idx(), root)?;
        self.agf_set(agno, AGF_LEVEL + 4 * t.idx(), levels)
    }

    /// Replace the record `old` by `new`, which has the same key.
    pub fn rec_replace(&mut self, agno: u32, t: Tree, old: &[u8], new: &[u8]) -> Result<()> {
        let key = t.lowkey_arr(old);
        let mut steps = self.path_to(agno, t, &key)?;
        let lvl = steps.len() - 1;
        let s = &mut steps[lvl];
        if s.idx >= numrecs(&s.b) || rec_at(t, &s.b, s.idx) != old || t.lowkey_arr(new) != key {
            return Err(LogError::Corrupt("btree: record to replace not found"));
        }
        let mut e = entry_get(t, &s.b, s.idx);
        e.data = new.to_vec();
        entry_set(t, &mut s.b, s.idx, &e);
        let (a, b) = (s.agbno, s.b.clone());
        self.store(agno, a, &b)
    }

    /// Blocks inserting a record at `probe` can take from the free space: one per full block on
    /// the way from the leaf up (a split), one more when the root splits too.
    pub(crate) fn insert_needs(&mut self, agno: u32, t: Tree, probe: &[u8]) -> Result<u32> {
        let steps = self.path_to(agno, t, probe)?;
        let mut need = 0;
        for s in steps.iter().rev() {
            if numrecs(&s.b) < max_entries(t, &s.b) {
                return Ok(need);
            }
            need += 1;
        }
        Ok(need + 1)
    }

    /// Insert a record.
    pub fn bt_insert(&mut self, agno: u32, t: Tree, rec: &[u8]) -> Result<()> {
        let key = t.lowkey_arr(rec);
        let steps = self.path_to(agno, t, &key)?;
        let lvl = steps.len() - 1;
        let mut es = try_entries(t, &steps[lvl].b)?;
        let idx = steps[lvl].idx;
        if idx < es.len() && t.cmp_low(&t.lowkey_arr(&es[idx].data), &key) == Ordering::Equal {
            return Err(LogError::Corrupt("btree: duplicate record"));
        }
        es.insert(idx, Entry { data: rec.to_vec(), ptr: 0 });
        self.split_up(agno, t, steps, lvl, es)
    }

    /// `steps[lvl]` holds one entry too many (`es`): split it, insert into the parent, repeat up.
    fn split_up(&mut self, agno: u32, t: Tree, mut steps: Vec<Step>, mut lvl: usize, mut es: Vec<Entry>) -> Result<()> {
        loop {
            let max = max_entries(t, &steps[lvl].b);
            if es.len() <= max {
                set_entries(t, &mut steps[lvl].b, &es);
                let (a, b) = (steps[lvl].agbno, steps[lvl].b.clone());
                self.store(agno, a, &b)?;
                return self.fix_up(agno, t, &mut steps, lvl);
            }
            let lv = level(&steps[lvl].b);
            let newno = self.get_block(agno, t)?;
            let left_n = es.len() - es.len() / 2;
            let right_es = es.split_off(left_n);
            let old_right = rightsib(&steps[lvl].b);
            let mut rb = init_block(&self.xl.sb, t, agno, newno, lv);
            set_leftsib(&mut rb, steps[lvl].agbno);
            set_rightsib(&mut rb, old_right);
            set_entries(t, &mut rb, &right_es);
            set_entries(t, &mut steps[lvl].b, &es);
            set_rightsib(&mut steps[lvl].b, newno);
            if old_right != NULLAGBLOCK {
                let mut ob = self.load(agno, t, old_right)?;
                set_leftsib(&mut ob, newno);
                self.store(agno, old_right, &ob)?;
            }
            let (a, lb) = (steps[lvl].agbno, steps[lvl].b.clone());
            self.store(agno, a, &lb)?;
            self.store_new(agno, newno, &rb)?;
            let left_entry = node_entry_for(t, &lb);
            let right_entry = node_entry_for(t, &rb);
            if lvl == 0 {
                // the root split: a new root over the two halves
                let nroot = self.get_block(agno, t)?;
                let mut nb = init_block(&self.xl.sb, t, agno, nroot, lv + 1);
                set_entries(
                    t,
                    &mut nb,
                    &[Entry { data: left_entry, ptr: a }, Entry { data: right_entry, ptr: newno }],
                );
                self.store_new(agno, nroot, &nb)?;
                return self.set_root(agno, t, nroot, lv as u32 + 2);
            }
            // parent: refresh the left entry, add the right one after it
            let pidx = steps[lvl - 1].idx;
            let mut pes = try_entries(t, &steps[lvl - 1].b)?;
            pes[pidx].data = left_entry;
            pes.insert(pidx + 1, Entry { data: right_entry, ptr: newno });
            lvl -= 1;
            es = pes;
        }
    }

    /// Delete the record equal to `rec`.
    pub fn bt_delete(&mut self, agno: u32, t: Tree, rec: &[u8]) -> Result<()> {
        let key = t.lowkey_arr(rec);
        let mut steps = self.path_to(agno, t, &key)?;
        let mut lvl = steps.len() - 1;
        {
            let s = &mut steps[lvl];
            let n = numrecs(&s.b);
            if s.idx >= n || rec_at(t, &s.b, s.idx) != rec {
                return Err(LogError::Corrupt("btree: record to delete not found"));
            }
            let mut es = try_entries(t, &s.b)?;
            es.remove(s.idx);
            set_entries(t, &mut s.b, &es);
        }
        loop {
            let (a, b) = (steps[lvl].agbno, steps[lvl].b.clone());
            self.store(agno, a, &b)?;
            let n = numrecs(&steps[lvl].b);
            if lvl == 0 {
                // the root: a node with one child is replaced by that child
                if steps.len() > 1 && n == 1 {
                    let child = ptr_at(t, &steps[0].b, 0);
                    let levels = steps.len() as u32 - 1;
                    self.set_root(agno, t, child, levels)?;
                    self.free_block(agno, t, steps[0].agbno)?;
                }
                return Ok(());
            }
            if n >= min_entries(t, &steps[lvl].b) {
                return self.fix_up(agno, t, &mut steps, lvl);
            }
            // Underflow: merge with or borrow from the neighbour under the same parent.
            let pn = numrecs(&steps[lvl - 1].b);
            let pidx = steps[lvl - 1].idx;
            if pn < 2 {
                return Err(LogError::Corrupt("btree: lone child under a non-root node"));
            }
            let (li, ri) = if pidx + 1 < pn { (pidx, pidx + 1) } else { (pidx - 1, pidx) };
            let cur_is_left = li == pidx;
            let other_no = ptr_at(t, &steps[lvl - 1].b, if cur_is_left { ri } else { li });
            let other = self.load(agno, t, other_no)?;
            let (lno, mut lb, rno, mut rb) =
                if cur_is_left { (steps[lvl].agbno, steps[lvl].b.clone(), other_no, other) } else { (other_no, other, steps[lvl].agbno, steps[lvl].b.clone()) };
            let mut les = try_entries(t, &lb)?;
            let mut res = try_entries(t, &rb)?;
            let max = max_entries(t, &lb);
            let mut pes = try_entries(t, &steps[lvl - 1].b)?;
            if les.len() + res.len() <= max {
                // merge the right block into the left one and free it
                let rr = rightsib(&rb);
                les.append(&mut res);
                set_entries(t, &mut lb, &les);
                set_rightsib(&mut lb, rr);
                if rr != NULLAGBLOCK {
                    let mut x = self.load(agno, t, rr)?;
                    set_leftsib(&mut x, lno);
                    self.store(agno, rr, &x)?;
                }
                self.store(agno, lno, &lb)?;
                self.free_block(agno, t, rno)?;
                pes[li].data = node_entry_for(t, &lb);
                pes.remove(ri);
                steps[lvl - 1].idx = li;
                set_entries(t, &mut steps[lvl - 1].b, &pes);
                lvl -= 1;
                continue;
            }
            // borrow: even the two out
            let total = les.len() + res.len();
            let want_left = total / 2;
            if les.len() < want_left {
                let k = want_left - les.len();
                les.extend(res.drain(..k));
            } else {
                let k = les.len() - want_left;
                let tail: Vec<Entry> = les.drain(les.len() - k..).collect();
                res.splice(0..0, tail);
            }
            set_entries(t, &mut lb, &les);
            set_entries(t, &mut rb, &res);
            self.store(agno, lno, &lb)?;
            self.store(agno, rno, &rb)?;
            pes[li].data = node_entry_for(t, &lb);
            pes[ri].data = node_entry_for(t, &rb);
            set_entries(t, &mut steps[lvl - 1].b, &pes);
            let (a, b) = (steps[lvl - 1].agbno, steps[lvl - 1].b.clone());
            self.store(agno, a, &b)?;
            return self.fix_up(agno, t, &mut steps, lvl - 1);
        }
    }

    // ---- lookups ----

    /// A free-space record read from a tree: not empty and inside the AG, off its headers.
    fn free_ok(&self, agno: u32, t: Tree, r: Option<Vec<u8>>) -> Result<Option<Vec<u8>>> {
        if let (Tree::Bno | Tree::Cnt, Some(x)) = (t, &r) {
            if rec_len(x) == 0 || rec_start(x) < self.ag_hdr_blocks() || rec_start(x) as u64 + rec_len(x) as u64 > self.xl.sb.ag_blocks(agno) as u64 {
                return Err(LogError::Corrupt("btree: free record outside the AG"));
            }
        }
        Ok(r)
    }

    /// Last record with low key <= `probe` (probe in `lowkey` form).
    pub fn rec_le(&mut self, agno: u32, t: Tree, probe: &[u8]) -> Result<Option<Vec<u8>>> {
        let r = self.rec_le_raw(agno, t, probe)?;
        self.free_ok(agno, t, r)
    }

    fn rec_le_raw(&mut self, agno: u32, t: Tree, probe: &[u8]) -> Result<Option<Vec<u8>>> {
        let steps = self.path_to(agno, t, probe)?;
        let leaf = steps.last().ok_or(LogError::Corrupt("btree: empty path"))?;
        let n = numrecs(&leaf.b);
        if leaf.idx < n && t.cmp_low(&t.lowkey_arr(rec_at(t, &leaf.b, leaf.idx)), probe) == Ordering::Equal {
            return Ok(Some(rec_at(t, &leaf.b, leaf.idx).to_vec()));
        }
        if leaf.idx > 0 {
            return Ok(Some(rec_at(t, &leaf.b, leaf.idx - 1).to_vec()));
        }
        let sib = leftsib(&leaf.b);
        if sib != NULLAGBLOCK {
            let b = self.load(agno, t, sib)?;
            if numrecs(&b) > 0 {
                return Ok(Some(rec_at(t, &b, numrecs(&b) - 1).to_vec()));
            }
            return Err(LogError::Corrupt("btree: empty leaf with siblings"));
        }
        Ok(None)
    }

    /// First record with low key >= `probe`.
    pub fn rec_ge(&mut self, agno: u32, t: Tree, probe: &[u8]) -> Result<Option<Vec<u8>>> {
        let r = self.rec_ge_raw(agno, t, probe)?;
        self.free_ok(agno, t, r)
    }

    fn rec_ge_raw(&mut self, agno: u32, t: Tree, probe: &[u8]) -> Result<Option<Vec<u8>>> {
        let steps = self.path_to(agno, t, probe)?;
        let leaf = steps.last().ok_or(LogError::Corrupt("btree: empty path"))?;
        if leaf.idx < numrecs(&leaf.b) {
            return Ok(Some(rec_at(t, &leaf.b, leaf.idx).to_vec()));
        }
        let sib = rightsib(&leaf.b);
        if sib != NULLAGBLOCK {
            let b = self.load(agno, t, sib)?;
            if numrecs(&b) > 0 {
                return Ok(Some(rec_at(t, &b, 0).to_vec()));
            }
            return Err(LogError::Corrupt("btree: empty leaf with siblings"));
        }
        Ok(None)
    }

    /// The record after (`fwd`) or before `rec`.
    pub fn rec_step(&mut self, agno: u32, t: Tree, rec: &[u8], fwd: bool) -> Result<Option<Vec<u8>>> {
        let r = self.rec_step_raw(agno, t, rec, fwd)?;
        self.free_ok(agno, t, r)
    }

    fn rec_step_raw(&mut self, agno: u32, t: Tree, rec: &[u8], fwd: bool) -> Result<Option<Vec<u8>>> {
        let steps = self.path_to(agno, t, &t.lowkey_arr(rec))?;
        let leaf = steps.last().ok_or(LogError::Corrupt("btree: empty path"))?;
        let n = numrecs(&leaf.b);
        let p = leaf.idx;
        if p >= n || rec_at(t, &leaf.b, p) != rec {
            return Err(LogError::Corrupt("btree: stepping from a missing record"));
        }
        if fwd {
            if p + 1 < n {
                return Ok(Some(rec_at(t, &leaf.b, p + 1).to_vec()));
            }
            let sib = rightsib(&leaf.b);
            if sib != NULLAGBLOCK {
                let b = self.load(agno, t, sib)?;
                if numrecs(&b) > 0 {
                    return Ok(Some(rec_at(t, &b, 0).to_vec()));
                }
                return Err(LogError::Corrupt("btree: empty leaf with siblings"));
            }
        } else {
            if p > 0 {
                return Ok(Some(rec_at(t, &leaf.b, p - 1).to_vec()));
            }
            let sib = leftsib(&leaf.b);
            if sib != NULLAGBLOCK {
                let b = self.load(agno, t, sib)?;
                if numrecs(&b) > 0 {
                    return Ok(Some(rec_at(t, &b, numrecs(&b) - 1).to_vec()));
                }
                return Err(LogError::Corrupt("btree: empty leaf with siblings"));
            }
        }
        Ok(None)
    }

    /// Rightmost record of a tree.
    pub fn last_rec(&mut self, agno: u32, t: Tree) -> Result<Option<Vec<u8>>> {
        let r = self.last_rec_raw(agno, t)?;
        self.free_ok(agno, t, r)
    }

    fn last_rec_raw(&mut self, agno: u32, t: Tree) -> Result<Option<Vec<u8>>> {
        let (mut cur, levels) = self.root_info(agno, t)?;
        if levels > 12 {
            return Err(LogError::Corrupt("btree root"));
        }
        for lvl in (0..levels).rev() {
            let b = self.load(agno, t, cur)?;
            if level(&b) as u32 != lvl {
                return Err(LogError::Corrupt("btree level"));
            }
            let n = numrecs(&b);
            if n == 0 {
                return Ok(None);
            }
            if level(&b) == 0 {
                return Ok(Some(rec_at(t, &b, n - 1).to_vec()));
            }
            cur = ptr_at(t, &b, n - 1);
        }
        Ok(None)
    }

    // ---- free space ----

    fn update_longest(&mut self, agno: u32) -> Result<()> {
        let l = match self.last_rec(agno, Tree::Cnt)? {
            Some(r) => rec_len(&r),
            None => 0,
        };
        if self.agf_get(agno, AGF_LONGEST)? != l {
            self.agf_set(agno, AGF_LONGEST, l)?;
        }
        Ok(())
    }

    fn fs_ins(&mut self, agno: u32, start: u32, len: u32) -> Result<()> {
        let r = alloc_rec(start, len);
        self.bt_insert(agno, Tree::Bno, &r)?;
        self.bt_insert(agno, Tree::Cnt, &r)
    }
    fn fs_del(&mut self, agno: u32, start: u32, len: u32) -> Result<()> {
        let r = alloc_rec(start, len);
        self.bt_delete(agno, Tree::Bno, &r)?;
        self.bt_delete(agno, Tree::Cnt, &r)
    }

    /// Add `len` blocks at `start` to the free space, merging with free neighbours. A range that
    /// overlaps free space is a double free: an error.
    pub fn free_now(&mut self, agno: u32, start: u32, len: u32) -> Result<()> {
        if len == 0 || start as u64 + len as u64 > self.xl.sb.ag_blocks(agno) as u64 {
            return Err(LogError::Corrupt("free: range outside the AG"));
        }
        let mut s = start;
        let mut l = len;
        let left = self.rec_le(agno, Tree::Bno, &alloc_rec(start, 0))?;
        if let Some(r) = left {
            let (rs, rl) = (rec_start(&r), rec_len(&r));
            if rs as u64 + rl as u64 > start as u64 {
                return Err(LogError::Corrupt("free: double free (left overlap)"));
            }
            if rs as u64 + rl as u64 == start as u64 {
                self.fs_del(agno, rs, rl)?;
                s = rs;
                l += rl;
            }
        }
        let right = self.rec_ge(agno, Tree::Bno, &alloc_rec(start, 0))?;
        if let Some(r) = right {
            let (rs, rl) = (rec_start(&r), rec_len(&r));
            if (rs as u64) < start as u64 + len as u64 {
                return Err(LogError::Corrupt("free: double free (right overlap)"));
            }
            if rs as u64 == start as u64 + len as u64 {
                self.fs_del(agno, rs, rl)?;
                l += rl;
            }
        }
        self.fs_ins(agno, s, l)?;
        self.agf_add(agno, AGF_FREEBLKS, len as i64)?;
        // free in core now, durable only after a log force: not for data until then
        self.xl.busy_add(self.tp, agno, start, len)?;
        self.update_longest(agno)
    }

    /// The first sub-range of [`s`, `s + l`) without busy blocks that holds `minlen` blocks, cut
    /// to `maxlen`. With `exact` the range must start at `s`.
    pub(crate) fn trim_busy(&self, agno: u32, s: u32, l: u32, minlen: u32, maxlen: u32, exact: bool) -> Option<(u32, u32)> {
        let end = s as u64 + l as u64;
        let mut cur = s as u64;
        let mut gaps: Vec<(u64, u64)> = Vec::new();
        for (bs, be) in self.xl.busy_ranges(self.tp, agno) {
            let (bs, be) = (bs as u64, be as u64);
            if be <= cur || bs >= end {
                continue;
            }
            if bs > cur {
                gaps.push((cur, bs));
            }
            cur = cur.max(be);
        }
        if cur < end {
            gaps.push((cur, end));
        }
        for (gs, ge) in gaps {
            if exact && gs != s as u64 {
                return None;
            }
            let gl = (ge - gs).min(maxlen as u64);
            if gl >= minlen as u64 {
                return Some((gs as u32, gl as u32));
            }
            if exact {
                return None;
            }
        }
        None
    }

    /// A free block that is not busy, for the AGFL or the refcount tree: the smallest free record that has one.
    pub(crate) fn take_free_block(&mut self, agno: u32) -> Result<(Vec<u8>, u32)> {
        for attempt in 0..2 {
            let mut r = self.rec_ge(agno, Tree::Cnt, &alloc_rec(0, 1))?;
            let mut steps = 0;
            while let Some(x) = r {
                if let Some((gs, _)) = self.trim_busy(agno, rec_start(&x), rec_len(&x), 1, 1, false) {
                    return Ok((x, gs));
                }
                steps += 1;
                if steps > 512 {
                    break;
                }
                r = self.rec_step(agno, Tree::Cnt, &x, true)?;
            }
            if attempt == 0 && self.xl.has_committed_busy(agno) {
                self.xl.log_force()?;
                continue;
            }
            break;
        }
        Err(LogError::NoSpace)
    }

    /// Remove `a_len` blocks at `a_start` from the free record `rec` (they must lie inside it).
    pub(crate) fn carve(&mut self, agno: u32, rec: &[u8], a_start: u32, a_len: u32) -> Result<()> {
        let (rs, rl) = (rec_start(rec), rec_len(rec));
        let (re, ae) = (rs as u64 + rl as u64, a_start as u64 + a_len as u64);
        if a_start < rs || ae > re || a_len == 0 {
            return Err(LogError::Corrupt("carve outside the free record"));
        }
        self.fs_del(agno, rs, rl)?;
        if a_start > rs {
            self.fs_ins(agno, rs, a_start - rs)?;
        }
        if ae < re {
            self.fs_ins(agno, ae as u32, (re - ae) as u32)?;
        }
        self.agf_add(agno, AGF_FREEBLKS, -(a_len as i64))?;
        self.update_longest(agno)
    }

    // ---- AGFL fixup ----

    fn levels(&mut self, agno: u32) -> Result<[u32; 3]> {
        Ok([self.agf_get(agno, AGF_LEVEL)?, self.agf_get(agno, AGF_LEVEL + 4)?, self.agf_get(agno, AGF_LEVEL + 8)?])
    }

    /// Bring the AGFL to the length the trees' depth needs: refill from free space when short,
    /// give blocks back when well over. Done before every allocation or free in the AG.
    pub fn agfl_fix(&mut self, agno: u32) -> Result<()> {
        for _ in 0..128 {
            let lv = self.levels(agno)?;
            let need = agfl_min_free(&self.xl.sb, lv);
            let have = self.agf_get(agno, AGF_FLCOUNT)? as usize;
            #[cfg(feature = "dbg")]
            std::eprintln!("agfl_fix ag {} have {} need {} levels {:?}", agno, have, need, lv);
            if have < need {
                let (r, b) = self.take_free_block(agno)?;
                self.carve(agno, &r, b, 1)?;
                self.rmap_map(agno, b, 1, OWN_AG, 0)?;
                self.agfl_push(agno, b)?;
            } else if have > need + 12 {
                let b = self.agfl_pop(agno)?;
                self.rmap_unmap(agno, b, 1, OWN_AG, 0)?;
                self.free_now(agno, b, 1)?;
            } else {
                return Ok(());
            }
        }
        Err(LogError::Corrupt("AGFL fixup does not converge"))
    }

    // ---- allocation ----

    /// Pick the free range for `req` in AG `agno`: (record, start, len).
    fn pick_raw(&mut self, agno: u32, req: &Req) -> Result<Option<(Vec<u8>, u32, u32)>> {
        if let (Some(near), true) = (req.near, req.exact) {
            if let Some(r) = self.rec_le(agno, Tree::Bno, &alloc_rec(near, 0))? {
                let (rs, rl) = (rec_start(&r), rec_len(&r));
                let end = rs as u64 + rl as u64;
                if rs <= near && (near as u64) < end {
                    let avail = (end - near as u64) as u32;
                    if avail >= req.minlen {
                        return Ok(Some((r, near, avail.min(req.maxlen))));
                    }
                }
            }
            return Ok(None);
        }
        if let Some(near) = req.near {
            // nearest free record that is long enough, a few steps either way from the hint
            let mut best: Option<(u64, Vec<u8>)> = None;
            let le = self.rec_le(agno, Tree::Bno, &alloc_rec(near, 0))?;
            for fwd in [false, true] {
                let mut r = if fwd {
                    match &le {
                        Some(x) => self.rec_step(agno, Tree::Bno, x, true)?,
                        None => self.rec_ge(agno, Tree::Bno, &alloc_rec(0, 0))?,
                    }
                } else {
                    le.clone()
                };
                for _ in 0..12 {
                    let x = match r {
                        Some(x) => x,
                        None => break,
                    };
                    if rec_len(&x) >= req.minlen {
                        let d = (near as i64 - rec_start(&x) as i64).unsigned_abs();
                        if best.as_ref().map_or(true, |b| d < b.0) {
                            best = Some((d, x));
                        }
                        break;
                    }
                    r = self.rec_step(agno, Tree::Bno, &x, fwd)?;
                }
            }
            return Ok(best.map(|(_, x)| {
                let l = rec_len(&x).min(req.maxlen);
                let s = rec_start(&x);
                (x, s, l)
            }));
        }
        // by size: the smallest record that holds maxlen, else the largest one
        if let Some(r) = self.rec_ge(agno, Tree::Cnt, &alloc_rec(0, req.maxlen))? {
            return Ok(Some((r.clone(), rec_start(&r), req.maxlen)));
        }
        if let Some(r) = self.last_rec(agno, Tree::Cnt)? {
            if rec_len(&r) >= req.minlen {
                return Ok(Some((r.clone(), rec_start(&r), rec_len(&r))));
            }
        }
        Ok(None)
    }

    /// `pick_raw` without busy blocks: the candidate record is trimmed to what is not busy. When
    /// that leaves nothing and committed frees are not durable yet, force the log (the frees
    /// become durable, not busy) and look again.
    fn pick(&mut self, agno: u32, req: &Req) -> Result<Option<(Vec<u8>, u32, u32)>> {
        for attempt in 0..2 {
            if let Some((rec, start, _len)) = self.pick_raw(agno, req)? {
                let exact = req.near.is_some() && req.exact;
                let (rs, rl) = if exact { (start, (rec_start(&rec) as u64 + rec_len(&rec) as u64 - start as u64) as u32) } else { (rec_start(&rec), rec_len(&rec)) };
                if let Some((gs, gl)) = self.trim_busy(agno, rs, rl, req.minlen, req.maxlen, exact) {
                    return Ok(Some((rec, gs, gl)));
                }
                if exact {
                    return Ok(None);
                }
            } else {
                return Ok(None);
            }
            if attempt == 0 && self.xl.has_committed_busy(agno) {
                self.xl.log_force()?;
                continue;
            }
            return Ok(None);
        }
        Ok(None)
    }

    /// Allocate within AG `agno` (its AGF lock held by the caller): AGFL fixup, choose, carve.
    /// No rmap record is made here. Nothing is dirtied when the answer is `None` without an AGFL
    /// refill (the candidate is checked first).
    pub fn alloc_in_ag(&mut self, agno: u32, req: &Req) -> Result<Option<Extent>> {
        if req.minlen == 0 || req.maxlen < req.minlen {
            return Err(LogError::Corrupt("alloc: bad length range"));
        }
        if self.pick(agno, req)?.is_none() {
            return Ok(None);
        }
        let lv = self.levels(agno)?;
        let need = agfl_min_free(&self.xl.sb, lv);
        let have = self.agf_get(agno, AGF_FLCOUNT)? as usize;
        let free = self.agf_get(agno, AGF_FREEBLKS)? as u64;
        if need > have && free < (need - have) as u64 + req.minlen as u64 {
            return Ok(None);
        }
        self.agfl_fix(agno)?;
        match self.pick(agno, req)? {
            None => Ok(None),
            Some((rec, start, len)) => {
                self.carve(agno, &rec, start, len)?;
                Ok(Some(Extent { agno, agbno: start, len }))
            }
        }
    }

    /// Allocate an extent, starting at AG `pref` and trying the others (trylock first, then in
    /// order). The rmap record for `req.owner` is queued in `d` (an RUI, finished by `finish`).
    pub fn alloc_vextent(&mut self, d: &mut Dfops, pref: u32, req: &Req) -> Result<Option<Extent>> {
        let n = self.xl.sb.agcount;
        // an exact request is about the preferred AG only: another AG's block at the same agbno
        // is not the continuation the caller asked for
        let only_pref = req.exact && req.near.is_some();
        // the last pass lets the AGFL's refill come out of the AG's floor: what the transaction was promised must
        // be found even when its own changes made the trees grow meanwhile
        for pass in 0..3 {
            for i in 0..if only_pref { 1 } else { n } {
                let agno = (pref + i) % n;
                let had = self.tp.has_ag(agno);
                if pass == 0 {
                    if !self.xl.try_lock_ag(self.tp, agno) {
                        continue;
                    }
                } else if self.xl.lock_ag(self.tp, agno).is_err() {
                    continue;
                }
                let longest = self.agf_get(agno, AGF_LONGEST)?;
                // the free-inode btree's reserve is not for files (see `fino_reserve`)
                let resv = self.alloc_floor(agno)? + if pass < 2 { self.xl.agfl_short(agno)? } else { 0 };
                let free = self.agf_get(agno, AGF_FREEBLKS)?.saturating_sub(resv);
                if longest < req.minlen || free < req.minlen {
                    if !had {
                        self.xl.unlock_ag(self.tp, agno);
                    }
                    continue;
                }
                let capped = Req { maxlen: req.maxlen.min(free), ..*req };
                match self.alloc_in_ag(agno, &capped) {
                    Ok(Some(e)) => {
                        if let Some((owner, off)) = req.owner.parts() {
                            // (a file with shared blocks: as in `free_extent`)
                            if off & RMAP_BMBT_BLOCK != 0 || self.may_share(owner, off) {
                                self.rmap_map(agno, e.agbno, e.len, owner, off)?;
                            } else {
                                d.rmap(RmapOp::Map, e, owner, off)?;
                            }
                        }
                        return Ok(Some(e));
                    }
                    Ok(None) | Err(LogError::NoSpace) => {}
                    Err(e) => return Err(e),
                }

            }
        }
        Ok(None)
    }

    /// Free an extent through the deferred-operation queue: an EFI for the free-space change and
    /// an RUI for the rmap record, finished by `finish` in rolled transactions.
    pub fn free_extent(&mut self, d: &mut Dfops, e: Extent, owner: Owner) -> Result<()> {
        let parts = owner.parts();
        let share = parts.is_some_and(|(o, off)| self.may_share(o, off));
        if share {
            let (refs, n) = crate::reflink::refc_at(self.xl, e.agno, e.agbno)?;
            if refs != 1 || n < e.len {
                return Err(LogError::Corrupt("free of a shared block"));
            }
        }
        d.free(e)?;
        if let Some((o, off)) = parts {
            // the record of a file with shared blocks cannot go through a plain RUI either: whoever finishes it
            // looks for it as if no other file's record could lie between
            if off & RMAP_BMBT_BLOCK != 0 || share {
                // a bmbt-block mapping cannot be carried by an RUI (Linux's recovery drops the flag),
                // so its record goes in the transaction that logs the EFI
                self.xl.lock_ag(self.tp, e.agno)?;
                self.agfl_fix_soft(e.agno)?;
                self.rmap_unmap(e.agno, e.agbno, e.len, o, off)?;
            } else {
                d.rmap(RmapOp::Unmap, e, o, off)?;
            }
        }
        Ok(())
    }

    // ---- reverse mappings ----

    fn rmap_probe(start: u32, owner: u64, off: u64) -> Vec<u8> {
        let mut k = Vec::with_capacity(20);
        k.extend_from_slice(&start.to_be_bytes());
        k.extend_from_slice(&owner.to_be_bytes());
        k.extend_from_slice(&off.to_be_bytes());
        k
    }

    pub(crate) fn mergeable(a: &[u8], b: &[u8]) -> bool {
        // a immediately before b, same owner and flags, contiguous in the file for inode owners
        let (ao, bo) = (be64(a, 8), be64(b, 8));
        let (af, bf) = (be64(a, 16), be64(b, 16));
        if ao != bo || (af & RMAP_FLAGS) != (bf & RMAP_FLAGS) {
            return false;
        }
        // blocks of a file's extent btree have no file offset: neighbours of one owner merge (what
        // `xfs_repair` expects of the rmapbt)
        let bmbt = af & RMAP_BMBT_BLOCK != 0;
        if rec_start(a) as u64 + rec_len(a) as u64 != rec_start(b) as u64 {
            return false;
        }
        if rec_len(a) as u64 + rec_len(b) as u64 > u32::MAX as u64 {
            return false;
        }
        bmbt || special_owner(ao) || (af & RMAP_OFF_MASK) + rec_len(a) as u64 == (bf & RMAP_OFF_MASK)
    }

    /// Record that `len` blocks at `start` belong to (`owner`, packed offset `off`).
    pub fn rmap_map(&mut self, agno: u32, start: u32, len: u32, owner: u64, off: u64) -> Result<()> {
        if self.may_share(owner, off) {
            return self.rmap_map_shared(agno, start, len, owner, off);
        }
        let mut nrec = rmap_rec(start, len, owner, off).to_vec();
        if start > 0 {
            if let Some(l) = self.rec_le(agno, Tree::Rmap, &Self::rmap_probe(start - 1, u64::MAX, u64::MAX))? {
                if rec_start(&l) as u64 + rec_len(&l) as u64 > start as u64 {
                    return Err(LogError::Corrupt("rmap: overlapping mapping (left)"));
                }
                if Self::mergeable(&l, &nrec) {
                    self.bt_delete(agno, Tree::Rmap, &l)?;
                    nrec = rmap_rec(rec_start(&l), rec_len(&l) + len, be64(&l, 8), be64(&l, 16)).to_vec();
                }
            }
        }
        if let Some(r) = self.rec_ge(agno, Tree::Rmap, &Self::rmap_probe(start, 0, 0))? {
            if (rec_start(&r) as u64) < start as u64 + len as u64 {
                return Err(LogError::Corrupt("rmap: overlapping mapping (right)"));
            }
            if Self::mergeable(&nrec, &r) {
                self.bt_delete(agno, Tree::Rmap, &r)?;
                nrec = rmap_rec(rec_start(&nrec), rec_len(&nrec) + rec_len(&r), be64(&nrec, 8), be64(&nrec, 16)).to_vec();
            }
        }
        self.bt_insert(agno, Tree::Rmap, &nrec)
    }

    /// Remove the mapping of `len` blocks at `start` (a whole record, or part of one: the rest
    /// stays mapped).
    pub fn rmap_unmap(&mut self, agno: u32, start: u32, len: u32, owner: u64, off: u64) -> Result<()> {
        if self.may_share(owner, off) {
            return self.rmap_unmap_shared(agno, start, len, owner, off);
        }
        let c = self
            .rec_le(agno, Tree::Rmap, &Self::rmap_probe(start, u64::MAX, u64::MAX))?
            .ok_or(LogError::Corrupt("rmap: unmap of an unmapped range"))?;
        let (cs, cl, co, cf) = (rec_start(&c), rec_len(&c), be64(&c, 8), be64(&c, 16));
        let end = start as u64 + len as u64;
        if co != owner || cs > start || (cs as u64 + cl as u64) < end {
            return Err(LogError::Corrupt("rmap: unmap does not match a record"));
        }
        let delta = (start - cs) as u64;
        let nooff = special_owner(owner) || cf & RMAP_BMBT_BLOCK != 0;
        if !nooff && (cf & RMAP_OFF_MASK) + delta != (off & RMAP_OFF_MASK) {
            return Err(LogError::Corrupt("rmap: unmap offset mismatch"));
        }
        self.bt_delete(agno, Tree::Rmap, &c)?;
        if start > cs {
            self.bt_insert(agno, Tree::Rmap, &rmap_rec(cs, start - cs, co, cf))?;
        }
        if end < cs as u64 + cl as u64 {
            let roff = if nooff { cf } else { (cf & RMAP_FLAGS) | ((cf & RMAP_OFF_MASK) + (end - cs as u64)) };
            self.bt_insert(agno, Tree::Rmap, &rmap_rec(end as u32, (cs as u64 + cl as u64 - end) as u32, co, roff))?;
        }
        Ok(())
    }

    /// Read-only check of AG `agno` as the buffer cache holds it now.
    pub fn verify_ag(&mut self, agno: u32) -> Result<AgView> {
        let sb = self.xl.sb.clone();
        let v = AgView::read(&CacheDev(&*self.xl), &sb, agno).map_err(LogError::Check)?;
        v.verify().map_err(LogError::Check)?;
        Ok(v)
    }
}

/// The log's buffer cache as a `BlockDev`.
pub struct CacheDev<'a, D: LogDev>(pub &'a XLog<D>);
impl<D: LogDev> BlockDev for CacheDev<'_, D> {
    fn read(&self, daddr: u64, buf: &mut [u8]) -> Result<()> {
        self.0.read_cached(daddr, buf)
    }
}

/// An AG's free space and rmap trees read back into plain vectors, for checks and for comparing
/// with `xfs_db` (`freesp`, `agf`).
#[derive(Debug, Clone)]
pub struct AgView {
    pub agno: u32,
    pub agblocks: u32,
    pub freeblks: u32,
    pub longest: u32,
    pub btreeblks: u32,
    pub rmap_blocks: u32,
    pub flfirst: u32,
    pub fllast: u32,
    pub flcount: u32,
    pub levels: [u32; 3],
    /// Free extents by start block.
    pub bno: Vec<(u32, u32)>,
    /// The cntbt's records in tree order.
    pub cnt: Vec<(u32, u32)>,
    /// rmap records (24 bytes each) in tree order.
    pub rmap: Vec<Vec<u8>>,
    /// Blocks per tree (all of them, root included), bno cnt rmap.
    pub tree_blocks: [u32; 3],
    pub agfl: Vec<u32>,
    /// refcount records (start, len, mappings), the staging extents (start has `REFC_COW`) last.
    pub refc: Vec<(u32, u32, u32)>,
}

impl AgView {
    pub fn read<B: BlockDev>(dev: &B, sb: &Superblock, agno: u32) -> core::result::Result<AgView, String> {
        let io = |_| String::from("read");
        let mut s = vec![0u8; 512];
        let base = sb.agb_daddr(agno, 0);
        dev.read(base + 1, &mut s).map_err(io)?;
        if be32(&s, 0) != AGF_MAGIC || be32(&s, 8) != agno {
            return Err(String::from("agf header"));
        }
        let mut v = AgView {
            agno,
            agblocks: sb.ag_blocks(agno),
            freeblks: be32(&s, AGF_FREEBLKS),
            longest: be32(&s, AGF_LONGEST),
            btreeblks: be32(&s, AGF_BTREEBLKS),
            rmap_blocks: be32(&s, AGF_RMAPBLKS),
            flfirst: be32(&s, AGF_FLFIRST),
            fllast: be32(&s, AGF_FLLAST),
            flcount: be32(&s, AGF_FLCOUNT),
            levels: [be32(&s, AGF_LEVEL), be32(&s, AGF_LEVEL + 4), be32(&s, AGF_LEVEL + 8)],
            bno: Vec::new(),
            cnt: Vec::new(),
            rmap: Vec::new(),
            tree_blocks: [0; 3],
            agfl: Vec::new(),
            refc: Vec::new(),
        };
        let roots = [be32(&s, AGF_ROOT), be32(&s, AGF_ROOT + 4), be32(&s, AGF_ROOT + 8)];
        let mut fl = vec![0u8; 512];
        dev.read(base + 3, &mut fl).map_err(io)?;
        let n = agfl_size(sb);
        for k in 0..v.flcount as usize {
            v.agfl.push(be32(&fl, agfl_slot_off((v.flfirst as usize + k) % n)));
        }
        for t in [Tree::Bno, Tree::Cnt, Tree::Rmap] {
            let mut recs: Vec<Vec<u8>> = Vec::new();
            let mut nblocks = 0u32;
            Self::walk(dev, sb, agno, t, roots[t.idx()], v.levels[t.idx()], &mut recs, &mut nblocks)?;
            v.tree_blocks[t.idx()] = nblocks;
            match t {
                Tree::Bno => v.bno = recs.iter().map(|r| (be32(r, 0), be32(r, 4))).collect(),
                Tree::Cnt => v.cnt = recs.iter().map(|r| (be32(r, 0), be32(r, 4))).collect(),
                Tree::Rmap => v.rmap = recs,
                Tree::Ino | Tree::Fino | Tree::Refc => return Err("btree: not an AG free-space tree".into()),
            }
        }
        if sb.features_ro_compat & xfs_core::feature::RO_COMPAT_REFLINK != 0 {
            let mut recs: Vec<Vec<u8>> = Vec::new();
            let mut nblocks = 0u32;
            Self::walk(dev, sb, agno, Tree::Refc, be32(&s, AGF_REFC_ROOT), be32(&s, AGF_REFC_LEVEL), &mut recs, &mut nblocks)?;
            if nblocks != be32(&s, AGF_REFCBLKS) {
                return Err(alloc::format!("agf_refcount_blocks {} but {} blocks", be32(&s, AGF_REFCBLKS), nblocks));
            }
            v.refc = recs.iter().map(|r| (be32(r, 0), be32(r, 4), be32(r, 8))).collect();
        }
        Ok(v)
    }

    /// Depth-first walk of one tree: records in order, block count, and the structural checks
    /// (levels, location, sibling chain, minimum fill of non-root blocks, parent keys).
    #[allow(clippy::too_many_arguments)]
    fn walk<B: BlockDev>(dev: &B, sb: &Superblock, agno: u32, t: Tree, root: u32, levels: u32, recs: &mut Vec<Vec<u8>>, nblocks: &mut u32) -> core::result::Result<(), String> {
        let bs = sb.blocksize as usize;
        let mut prev_at_level: Vec<u32> = vec![NULLAGBLOCK; levels as usize];
        let mut prev_right: Vec<u32> = vec![NULLAGBLOCK; levels as usize];
        let mut seen: Vec<bool> = vec![false; levels as usize];
        let mut stack: Vec<(u32, u32, Option<Vec<u8>>, bool)> = vec![(root, levels, None, true)];
        while let Some((bno, lvl, want_entry, is_root)) = stack.pop() {
            let mut b = vec![0u8; bs];
            let d = sb.agb_daddr(agno, bno);
            dev.read(d, &mut b).map_err(|_| String::from("read"))?;
            if be32(&b, 0) != t.magic() || be64(&b, H_BLKNO) != d || be32(&b, H_OWNER) != agno || level(&b) as u32 + 1 != lvl {
                return Err(alloc::format!("{:?} block {} header", t, bno));
            }
            *nblocks += 1;
            let n = numrecs(&b);
            if n > max_entries(t, &b) || (!is_root && n < min_entries(t, &b)) || n == 0 && !(is_root && lvl == 1) {
                return Err(alloc::format!("{:?} block {} numrecs {}", t, bno, n));
            }
            let li = (lvl - 1) as usize;
            if leftsib(&b) != prev_at_level[li] {
                return Err(alloc::format!("{:?} block {} leftsib {} want {}", t, bno, leftsib(&b), prev_at_level[li]));
            }
            if seen[li] && prev_right[li] != bno {
                return Err(alloc::format!("{:?} block {}: left neighbour's rightsib is {}", t, bno, prev_right[li]));
            }
            seen[li] = true;
            prev_right[li] = rightsib(&b);
            prev_at_level[li] = bno;
            if let Some(w) = &want_entry {
                if node_entry_for(t, &b) != *w {
                    return Err(alloc::format!("{:?} block {} parent key mismatch: parent {:02x?} block says {:02x?}", t, bno, w, node_entry_for(t, &b)));
                }
            }
            if lvl == 1 {
                for i in 0..n {
                    recs.push(rec_at(t, &b, i).to_vec());
                }
            } else {
                // push children in reverse so they pop left to right
                for i in (0..n).rev() {
                    stack.push((ptr_at(t, &b, i), lvl - 1, Some(key_at(t, &b, i).to_vec()), false));
                }
            }
        }
        if prev_right.iter().any(|r| *r != NULLAGBLOCK) {
            return Err(alloc::format!("{:?}: rightmost block has a rightsib", t));
        }
        Ok(())
    }

    /// The ranges that more than one file mapping covers: (start, len, mappings).
    fn shared_by_rmap(&self) -> Vec<(u32, u32, u32)> {
        let mut ev: Vec<(u32, i32)> = Vec::new();
        for r in &self.rmap {
            if !special_owner(be64(r, 8)) && be64(r, 16) & (RMAP_ATTR_FORK | RMAP_BMBT_BLOCK) == 0 {
                ev.push((rec_start(r), 1));
                ev.push((rec_start(r) + rec_len(r), -1));
            }
        }
        ev.sort_unstable();
        let (mut out, mut n, mut i): (Vec<(u32, u32, u32)>, i32, usize) = (Vec::new(), 0, 0);
        while i < ev.len() {
            let at = ev[i].0;
            while i < ev.len() && ev[i].0 == at {
                n += ev[i].1;
                i += 1;
            }
            let Some(next) = ev.get(i).filter(|_| n > 1) else { continue };
            match out.last_mut() {
                Some(l) if l.0 + l.1 == at && l.2 == n as u32 => l.1 += next.0 - at,
                _ => out.push((at, next.0 - at, n as u32)),
            }
        }
        out
    }

    /// Consistency of the trees with each other and with the AGF counters.
    pub fn verify(&self) -> core::result::Result<(), String> {
        let mut sum = 0u64;
        let mut longest = 0u32;
        let mut prev_end = 0u64;
        for (i, &(s, l)) in self.bno.iter().enumerate() {
            if l == 0 || (i > 0 && (s as u64) < prev_end) {
                return Err(alloc::format!("bnobt record {} ({},{}) overlaps or is empty", i, s, l));
            }
            if i > 0 && s as u64 == prev_end {
                return Err(alloc::format!("bnobt records {} and {} are adjacent, not merged", i - 1, i));
            }
            prev_end = s as u64 + l as u64;
            if prev_end > self.agblocks as u64 {
                return Err(String::from("bnobt record past the AG end"));
            }
            sum += l as u64;
            longest = longest.max(l);
        }
        let mut c = self.cnt.clone();
        c.sort_by_key(|&(s, l)| (l, s));
        if c != self.cnt {
            return Err(String::from("cntbt not in (length, start) order"));
        }
        let mut b = self.bno.clone();
        b.sort_by_key(|&(s, l)| (l, s));
        if b != self.cnt {
            return Err(String::from("bnobt and cntbt hold different records"));
        }
        if sum != self.freeblks as u64 {
            return Err(alloc::format!("agf_freeblks {} but records sum {}", self.freeblks, sum));
        }
        if longest != self.longest {
            return Err(alloc::format!("agf_longest {} but longest record {}", self.longest, longest));
        }
        let nonroot = self.tree_blocks[0] + self.tree_blocks[1] + self.tree_blocks[2] - 3;
        if nonroot != self.btreeblks {
            return Err(alloc::format!("agf_btreeblks {} but {} non-root blocks", self.btreeblks, nonroot));
        }
        if self.tree_blocks[2] != self.rmap_blocks {
            return Err(alloc::format!("agf_rmap_blocks {} but {} blocks", self.rmap_blocks, self.tree_blocks[2]));
        }
        if self.agfl.len() != self.flcount as usize {
            return Err(String::from("agfl count"));
        }
        // rmap records: sorted (they may overlap each other: shared extents of reflinked files)
        // and clear of the free space
        for i in 1..self.rmap.len() {
            if Tree::Rmap.cmp_rec(&self.rmap[i - 1], &self.rmap[i]) != Ordering::Less {
                return Err(String::from("rmapbt not sorted"));
            }
        }
        let mut fi = 0usize;
        for r in &self.rmap {
            let (s, e) = (rec_start(r) as u64, rec_start(r) as u64 + rec_len(r) as u64);
            while fi < self.bno.len() && (self.bno[fi].0 as u64 + self.bno[fi].1 as u64) <= s {
                fi += 1;
            }
            if fi < self.bno.len() && (self.bno[fi].0 as u64) < e {
                return Err(alloc::format!("block {} is both free and mapped", self.bno[fi].0.max(s as u32)));
            }
        }
        // the refcount records are what the file mappings say (a volume without reverse mappings cannot tell)
        if !self.rmap.is_empty() {
            let have: Vec<_> = self.refc.iter().copied().filter(|r| r.0 & REFC_COW == 0).collect();
            let want = self.shared_by_rmap();
            if have != want {
                let at = have.iter().zip(&want).position(|(a, b)| a != b).unwrap_or(have.len().min(want.len()));
                return Err(alloc::format!("refcount record {}: {:?}, the mappings say {:?}", at, have.get(at), want.get(at)));
            }
        }
        // the AGFL blocks are mapped to the AG
        for &b in &self.agfl {
            let ok = self.rmap.iter().any(|r| be64(r, 8) == OWN_AG && rec_start(r) <= b && (b as u64) < rec_start(r) as u64 + rec_len(r) as u64);
            if !ok {
                return Err(alloc::format!("AGFL block {} has no OWN_AG rmap record", b));
            }
        }
        Ok(())
    }
}

/// `entries` that fails with ENOMEM (each entry is a heap copy of its bytes).
fn try_entries(t: Tree, b: &[u8]) -> Result<Vec<Entry>> {
    use xfs_core::allocfmt::{key_at, ptr_at};
    let n = numrecs(b);
    let mut v = try_with_cap(n)?;
    for i in 0..n {
        let leaf = level(b) == 0;
        let data = try_bytes(if leaf { rec_at(t, b, i) } else { key_at(t, b, i) })?;
        v.push(Entry { data, ptr: if leaf { 0 } else { ptr_at(t, b, i) } });
    }
    Ok(v)
}
