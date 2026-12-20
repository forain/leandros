//! Inode allocation inside log transactions (lane xfsinode): allocating and freeing inodes with
//! the inode btree and the free-inode btree (both kept in step), inode chunk creation (full and
//! sparse chunks, the ICREATE log item, new cluster buffers that only go home), whole-chunk
//! freeing, the AGI counters including the btree block counts, and the unlinked lists (the 64 AGI
//! buckets and di_next_unlinked).
//!
//! Written from the public XFS book (inode allocation, the inode and free-inode btrees, sparse
//! inodes, unlinked pointers) and from `xfs_db` dumps of images the Linux tools made. No Linux or
//! xfsprogs source was read. The oracle is Linux: it must replay our logs (including the
//! recovery of our unlinked lists) and `xfs_repair -n` must be clean (tests/xfs/xfsinode-test.sh).
//!
//! Model. Every operation works in the caller's transaction and touches one AG (the AG lock of
//! the allocator, which also guards the AGI). Inode records are (startino, holemask, count,
//! freecount, free): a free bit per inode, holes carry free bits set; the free-inode btree holds
//! exactly the records with freecount > 0. A chunk is created when the AG has no free inode: a
//! full chunk (64 inodes, aligned to its own size) when the free space has one, else, with sparse
//! inodes, one cluster-sized granule inside the 64-inode region it belongs to (merged into the
//! region's record when that exists). A chunk whose inodes are all free again is released as a
//! whole: its record leaves both trees, its blocks go back to free space and rmapbt, its cluster
//! buffers are cancelled. Inode btree blocks come from the free space (not the AGFL), mapped to
//! OWN_INOBT; agi_iblocks / agi_fblocks count them with the root.
//!
//! Placement. derived: Linux's AGI verifier refuses an unlinked-list entry below the first inode
//! chunk position (agino 64 on the 1 KiB image: the first chunk-aligned block after the headers
//! and btree roots), so no chunk or granule is placed in the first chunk-sized span of an AG.
//!
//! Test hooks (`XLog::ino_break`): 1 = a free leaves the free-inode btree stale, 2 = no ICREATE
//! item for a new chunk, 3 = the unlinked pointer is not logged through the cluster buffer, 4 = an
//! allocated inode's agi_freecount is not decremented, 5 = a new inode without the bigtime and
//! nrext64 flags.
use crate::space::*;
use crate::write::*;
use crate::*;
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;
use xfs_core::ag::Agi;
use xfs_core::allocfmt::*;
use xfs_core::btree::{BtKind, InobtRec, SBlock};
use xfs_core::feature::*;
use xfs_core::inofmt::*;
use xfs_core::sb::{Superblock, NULLAGBLOCK};
use xfs_core::util::*;

/// Block geometry of inode chunks.
struct Geo {
    chunk_blocks: u32,
    cl_blocks: u32,
    gran_blocks: u32,
    inopb: u32,
}

impl<'a, D: LogDev> Alloc<'a, D> {
    fn geo(&self) -> Result<Geo> {
        let sb = &self.xl.sb;
        let inopb = sb.inopblock as u32;
        if inopb == 0 || sb.inodesize != 512 && sb.inodesize != 256 && sb.inodesize != 1024 {
            return Err(LogError::Unsupported("inode size"));
        }
        let chunk_blocks = INODES_PER_CHUNK * sb.inodesize as u32 / sb.blocksize;
        let cl_blocks = cluster_blocks(sb);
        let gran_blocks = if sb.features_incompat & INCOMPAT_SPINODES != 0 { sb.spino_align } else { chunk_blocks };
        if chunk_blocks == 0 || chunk_blocks % cl_blocks != 0 || gran_blocks == 0 || gran_blocks % cl_blocks != 0 || chunk_blocks % gran_blocks != 0 {
            return Err(LogError::Unsupported("inode chunk geometry"));
        }
        if gran_blocks * inopb % INODES_PER_HOLE_BIT != 0 {
            return Err(LogError::Unsupported("sparse granule"));
        }
        Ok(Geo { chunk_blocks, cl_blocks, gran_blocks, inopb })
    }
    fn has_inobtcnt(&self) -> bool {
        self.xl.sb.features_ro_compat & RO_COMPAT_INOBTCNT != 0
    }

    // ---- AGI ----

    fn agi_d(&self, agno: u32) -> u64 {
        self.xl.sb.agb_daddr(agno, 0) + 2
    }
    pub fn agi_get(&mut self, agno: u32, off: usize) -> Result<u32> {
        let d = self.agi_d(agno);
        let b = self.xl.buf_get(self.tp, d, 1, BLFT_AGI)?;
        if be32(b, 0) != xfs_core::ag::AGI_MAGIC || be32(b, 8) != agno {
            return Err(LogError::Corrupt("agi"));
        }
        Ok(be32(b, off))
    }
    fn agi_set(&mut self, agno: u32, off: usize, v: u32) -> Result<()> {
        let d = self.agi_d(agno);
        let b = self.xl.buf_get(self.tp, d, 1, BLFT_AGI)?;
        b[off..off + 4].copy_from_slice(&v.to_be_bytes());
        self.xl.log_buf(self.tp, d, off, 4)
    }
    fn agi_add(&mut self, agno: u32, off: usize, delta: i64) -> Result<()> {
        let v = self.agi_get(agno, off)? as i64 + delta;
        if v < 0 || v > u32::MAX as i64 {
            return Err(LogError::Corrupt("agi counter range"));
        }
        self.agi_set(agno, off, v as u32)
    }
    pub(crate) fn agi_root_info(&mut self, agno: u32, t: Tree) -> Result<(u32, u32)> {
        let (r, l) = if t == Tree::Ino { (AGI_ROOT, AGI_LEVEL) } else { (AGI_FREE_ROOT, AGI_FREE_LEVEL) };
        Ok((self.agi_get(agno, r)?, self.agi_get(agno, l)?))
    }
    pub(crate) fn agi_set_root(&mut self, agno: u32, t: Tree, root: u32, levels: u32) -> Result<()> {
        let (r, l) = if t == Tree::Ino { (AGI_ROOT, AGI_LEVEL) } else { (AGI_FREE_ROOT, AGI_FREE_LEVEL) };
        self.agi_set(agno, r, root)?;
        self.agi_set(agno, l, levels)
    }
    fn cnt_off(t: Tree) -> usize {
        if t == Tree::Ino {
            AGI_IBLOCKS
        } else {
            AGI_FBLOCKS
        }
    }

    /// A block for an inode btree: a single block from the free space, mapped to OWN_INOBT.
    pub(crate) fn ino_get_block(&mut self, agno: u32, t: Tree) -> Result<u32> {
        let req = Req { minlen: 1, maxlen: 1, near: None, exact: false, owner: Owner::None };
        let e = self.alloc_in_ag(agno, &req)?.ok_or(LogError::NoSpace)?;
        self.rmap_map(agno, e.agbno, 1, OWN_INOBT, 0)?;
        if self.has_inobtcnt() {
            self.agi_add(agno, Self::cnt_off(t), 1)?;
        }
        Ok(e.agbno)
    }

    /// An inode btree block that is no longer needed goes back to the free space.
    pub(crate) fn ino_free_block(&mut self, agno: u32, t: Tree, agbno: u32) -> Result<()> {
        self.agfl_fix_soft(agno)?;
        self.rmap_unmap(agno, agbno, 1, OWN_INOBT, 0)?;
        self.free_now(agno, agbno, 1)?;
        self.agfl_fix_soft(agno)?;
        if self.has_inobtcnt() {
            self.agi_add(agno, Self::cnt_off(t), -1)?;
        }
        let d = self.xl.sb.agb_daddr(agno, agbno);
        let bb = self.xl.sb.blocksize / 512;
        self.xl.buf_inval(self.tp, d, bb, BLFT_BTREE)
    }

    // ---- records ----

    fn probe(startino: u32) -> [u8; 4] {
        startino.to_be_bytes()
    }

    /// The chunk record that holds `agino`, if any.
    fn rec_of(&mut self, agno: u32, agino: u32) -> Result<Option<InobtRec>> {
        if let Some(r) = self.rec_le(agno, Tree::Ino, &Self::probe(agino))? {
            let rec = InobtRec::parse(&r, true);
            if agino >= rec.startino && agino < rec.startino + INODES_PER_CHUNK {
                return Ok(Some(rec));
            }
        }
        Ok(None)
    }

    // ---- space for the inode btrees ----

    /// Free blocks of the AG that are not busy (the most an allocation can count on).
    fn spare_blocks(&mut self, agno: u32) -> Result<u64> {
        let free = self.agf_get(agno, AGF_FREEBLKS)? as u64;
        let busy: u64 = self.xl.busy_ranges(self.tp, agno).iter().map(|(s, e)| (*e - *s) as u64).sum();
        Ok(free.saturating_sub(busy))
    }

    /// Blocks the free-inode btree may need for one more record (every level splits, plus a new
    /// root): kept free in every AG so that freeing the last inode of a full chunk cannot run out.
    pub(crate) fn fino_reserve(&mut self, agno: u32) -> Result<u32> {
        if self.xl.sb.features_ro_compat & RO_COMPAT_FINOBT == 0 {
            return Ok(0);
        }
        Ok(self.agi_get(agno, AGI_FREE_LEVEL)? + 1)
    }

    /// Free blocks of the AG that allocations for files, directories and inode chunks leave alone:
    /// what its reverse-map and free-inode trees can still grow to (`XLog::ag_floor`), at least
    /// the free-inode tree's reserve for one more record. Only that much for an operation that
    /// frees space (`Resv::Free`).
    pub(crate) fn alloc_floor(&mut self, agno: u32) -> Result<u32> {
        if self.xl.wr_break & WR_BREAK_INOSPACE != 0 {
            return Ok(0);
        }
        let small = self.fino_reserve(agno)?;
        if self.tp.kind == Resv::Free || self.xl.wr_break & WR_BREAK_NOFLOOR != 0 {
            return Ok(small);
        }
        Ok(small.max(self.xl.ag_floor(agno)?))
    }

    /// Whether the AG can take `nblocks` more blocks of inode chunk (whose first inode is
    /// `startino`) and still split what the record inserts split in both inode btrees (and keep
    /// the free-inode btree's reserve). Checked before anything of the chunk is dirtied: a full AG
    /// answers "no space" instead of failing half way. A log force makes freed blocks usable
    /// first when that is what is missing.
    fn ino_space_ok(&mut self, agno: u32, nblocks: u32, startino: u32) -> Result<bool> {
        if self.xl.wr_break & WR_BREAK_INOSPACE != 0 {
            return Ok(true);
        }
        let p = Self::probe(startino);
        let need = nblocks as u64 + (self.insert_needs(agno, Tree::Ino, &p)? + self.insert_needs(agno, Tree::Fino, &p)? + self.alloc_floor(agno)?) as u64;
        for attempt in 0..2 {
            if self.spare_blocks(agno)? >= need {
                return Ok(true);
            }
            if attempt == 0 && self.xl.has_committed_busy(agno) {
                self.xl.log_force()?;
                continue;
            }
        }
        Ok(false)
    }

    // ---- chunk creation ----

    /// First aligned range of `len` blocks in the free space of `agno` that is not busy and
    /// satisfies `ok`.
    fn find_aligned(&mut self, agno: u32, len: u32, ok: &dyn Fn(u32) -> bool) -> Result<Option<u32>> {
        let ag_blocks = self.xl.sb.ag_blocks(agno);
        for attempt in 0..2 {
            let mut r = self.rec_ge(agno, Tree::Bno, &alloc_rec(0, 0))?;
            let mut steps = 0;
            while let Some(x) = r {
                let (rs, rl) = (be32(&x, 0) as u64, be32(&x, 4) as u64);
                let a = (rs + len as u64 - 1) / len as u64 * len as u64;
                if a + len as u64 <= rs + rl && a + len as u64 <= ag_blocks as u64 {
                    let a = a as u32;
                    if ok(a) && self.trim_busy(agno, a, len, len, len, true).is_some() {
                        return Ok(Some(a));
                    }
                }
                steps += 1;
                if steps > 8192 {
                    break;
                }
                r = self.rec_step(agno, Tree::Bno, &x, true)?;
            }
            if attempt == 0 && self.xl.has_committed_busy(agno) {
                self.xl.log_force()?;
                continue;
            }
            break;
        }
        Ok(None)
    }

    /// Create a chunk (or a sparse part of one) in `agno`: false when no space.
    fn chunk_alloc(&mut self, agno: u32) -> Result<bool> {
        let g = self.geo()?;
        match self.agfl_fix(agno) {
            Err(LogError::NoSpace) => return Ok(false),
            r => r?,
        }
        let sparse = self.xl.sb.features_incompat & INCOMPAT_SPINODES != 0;
        let ag_blocks = self.xl.sb.ag_blocks(agno);
        if let Some(start) = self.find_aligned(agno, g.chunk_blocks, &|a| a >= g.chunk_blocks)? {
            if !self.ino_space_ok(agno, g.chunk_blocks, start * g.inopb)? {
                return Ok(false);
            }
            let rec = InobtRec { startino: start * g.inopb, holemask: 0, count: 64, freecount: 64, free: ALL_FREE };
            self.make_chunk(agno, &g, start, g.chunk_blocks, None, rec)?;
            return Ok(true);
        }
        if !sparse || g.gran_blocks == g.chunk_blocks {
            return Ok(false);
        }
        // a granule: its region must end inside the AG and not already hold this granule
        let mut cache: Vec<(u32, Option<InobtRec>)> = Vec::new();
        let mut cand = None;
        let mut skip: Vec<u32> = Vec::new();
        for _ in 0..64 {
            let sk = skip.clone();
            let s = self.find_aligned(agno, g.gran_blocks, &|a| a >= g.chunk_blocks && !sk.contains(&a) && a - a % g.chunk_blocks + g.chunk_blocks <= ag_blocks)?;
            let a = match s {
                Some(a) => a,
                None => break,
            };
            let base = a - a % g.chunk_blocks;
            let rec = self.rec_of(agno, base * g.inopb)?;
            let slot = (a - base) * g.inopb;
            let hole_ok = rec.map_or(true, |r| (slot..slot + g.gran_blocks * g.inopb).all(|i| !r.slot_present(i)));
            cache.push((a, rec));
            if hole_ok {
                cand = Some((a, rec));
                break;
            }
            skip.push(a);
        }
        let (a, rec) = match cand {
            Some(c) => c,
            None => return Ok(false),
        };
        let base = a - a % g.chunk_blocks;
        if !self.ino_space_ok(agno, g.gran_blocks, base * g.inopb)? {
            return Ok(false);
        }
        let slot = (a - base) * g.inopb;
        let nino = g.gran_blocks * g.inopb;
        let newrec = match rec {
            None => fresh_rec(base * g.inopb, slot, nino),
            Some(mut r) => {
                for b in slot / INODES_PER_HOLE_BIT..(slot + nino) / INODES_PER_HOLE_BIT {
                    r.holemask &= !(1 << b);
                }
                r.count += nino as u8;
                r.freecount += nino as u8;
                r
            }
        };
        self.make_chunk(agno, &g, a, g.gran_blocks, rec, newrec)?;
        Ok(true)
    }

    /// Take `nblocks` at `start` out of the free space and make them inodes: rmap, the records of
    /// both trees (`old` is the record that existed, `new` the one that replaces or creates it),
    /// the AGI counters, the new cluster buffers and the ICREATE item.
    fn make_chunk(&mut self, agno: u32, g: &Geo, start: u32, nblocks: u32, old: Option<InobtRec>, new: InobtRec) -> Result<()> {
        let rec = self
            .rec_le(agno, Tree::Bno, &alloc_rec(start, 0))?
            .filter(|r| be32(r, 0) <= start && be32(r, 0) as u64 + be32(r, 4) as u64 >= start as u64 + nblocks as u64)
            .ok_or(LogError::Corrupt("chunk range is not free"))?;
        self.carve(agno, &rec, start, nblocks)?;
        self.rmap_map(agno, start, nblocks, OWN_INODES, 0)?;
        let ninodes = nblocks * g.inopb;
        match old {
            None => {
                self.bt_insert(agno, Tree::Ino, &inobt_rec_bytes(&new))?;
                self.bt_insert(agno, Tree::Fino, &inobt_rec_bytes(&new))?;
            }
            Some(o) => {
                self.rec_replace(agno, Tree::Ino, &inobt_rec_bytes(&o), &inobt_rec_bytes(&new))?;
                if o.freecount > 0 {
                    self.rec_replace(agno, Tree::Fino, &inobt_rec_bytes(&o), &inobt_rec_bytes(&new))?;
                } else {
                    self.bt_insert(agno, Tree::Fino, &inobt_rec_bytes(&new))?;
                }
            }
        }
        self.agi_add(agno, AGI_COUNT, ninodes as i64)?;
        self.agi_add(agno, AGI_FREECOUNT, ninodes as i64)?;
        let gen = self.xl.rand32();
        let bs = self.xl.sb.blocksize as usize;
        for c in 0..nblocks / g.cl_blocks {
            let agbno = start + c * g.cl_blocks;
            let mut data = vec![0u8; g.cl_blocks as usize * bs];
            let isz = self.xl.sb.inodesize as usize;
            for (k, ip) in data.chunks_mut(isz).enumerate() {
                let ino = self.xl.sb.make_ino(agno, agbno * g.inopb + k as u32);
                init_inode_slot(ip, &self.xl.sb, ino, gen);
            }
            let d = self.xl.sb.agb_daddr(agno, agbno);
            self.xl.buf_init(self.tp, d, (g.cl_blocks as usize * bs / 512) as u32, BLFT_DINO, data)?;
        }
        if self.xl.ino_break != 2 {
            self.xl.log_icreate(self.tp, agno, start, ninodes, nblocks, gen);
        }
        Ok(())
    }

    // ---- allocate ----

    /// Allocate an inode, starting at AG `pref` and trying the others in order. The inode is set
    /// up as a new one (mode, ids, link count, times in the format the features select, no
    /// extents) and logged. `now` is (seconds since the Unix epoch, nanoseconds). None: no space.
    pub fn ialloc(&mut self, pref: u32, mode: u16, uid: u32, gid: u32, nlink: u32, now: (i64, u32)) -> Result<Option<u64>> {
        if self.xl.sb.features_ro_compat & RO_COMPAT_FINOBT == 0 {
            return Err(LogError::Unsupported("inode allocation without the free-inode btree"));
        }
        let n = self.xl.sb.agcount;
        for i in 0..n {
            let agno = (pref + i) % n;
            let had = self.tp.locked_ags().contains(&agno);
            if self.xl.lock_ag(self.tp, agno).is_err() {
                continue;
            }
            if let Some(ino) = self.ialloc_in_ag(agno)? {
                let sb = self.xl.sb.clone();
                let brk = self.xl.ino_break;
                let ip = self.xl.inode_mut(self.tp, ino)?;
                fill_new_inode(ip, &sb, mode, uid, gid, nlink, now);
                if brk == 5 {
                    ip[120..128].fill(0);
                }
                self.xl.log_inode(self.tp, ino)?;
                return Ok(Some(ino));
            }
            if !had {
                self.xl.unlock_ag(self.tp, agno);
            }
        }
        Ok(None)
    }

    fn ialloc_in_ag(&mut self, agno: u32) -> Result<Option<u64>> {
        if self.agi_get(agno, AGI_FREECOUNT)? == 0 && !self.chunk_alloc(agno)? {
            return Ok(None);
        }
        let r = self.rec_ge(agno, Tree::Fino, &Self::probe(0))?.ok_or(LogError::Corrupt("free inodes counted, none in the finobt"))?;
        let rec = InobtRec::parse(&r, true);
        let slot = first_free(&rec).ok_or(LogError::Corrupt("finobt record without a free inode"))?;
        let mut nr = rec;
        nr.free &= !(1u64 << slot);
        nr.freecount -= 1;
        let (ob, nb) = (inobt_rec_bytes(&rec), inobt_rec_bytes(&nr));
        self.rec_replace(agno, Tree::Ino, &ob, &nb)?;
        if nr.freecount == 0 {
            self.bt_delete(agno, Tree::Fino, &ob)?;
        } else {
            self.rec_replace(agno, Tree::Fino, &ob, &nb)?;
        }
        if self.xl.ino_break != 4 {
            self.agi_add(agno, AGI_FREECOUNT, -1)?;
        }
        let agino = rec.startino + slot;
        self.agi_set(agno, AGI_NEWINO, agino)?;
        Ok(Some(self.xl.sb.make_ino(agno, agino)))
    }

    // ---- free ----

    /// Free inode `ino` (its link count is 0 and it is off the unlinked lists): the inode goes to
    /// the free state, the records follow, and a chunk that is all free is released.
    pub fn ifree(&mut self, ino: u64) -> Result<()> {
        let g = self.geo()?;
        let (agno, agino) = (self.xl.sb.ino_agno(ino), self.xl.sb.ino_agino(ino));
        self.xl.lock_ag(self.tp, agno)?;
        let rec = self.rec_of(agno, agino)?.ok_or(LogError::Corrupt("ifree: no chunk record"))?;
        let slot = agino - rec.startino;
        if !rec.slot_present(slot) || rec.slot_free(slot) {
            return Err(LogError::Corrupt("ifree: inode is not allocated"));
        }
        // the last allocated inode of a full chunk goes back into the free-inode btree, which may
        // need blocks: fail before anything is dirtied when the AG cannot give them
        if rec.freecount == 0 && (rec.free | (1u64 << slot)) != ALL_FREE && self.xl.wr_break & WR_BREAK_INOSPACE == 0 {
            let need = self.insert_needs(agno, Tree::Fino, &Self::probe(rec.startino))? as u64;
            let mut ok = self.spare_blocks(agno)? >= need;
            if !ok && self.xl.has_committed_busy(agno) {
                self.xl.log_force()?;
                ok = self.spare_blocks(agno)? >= need;
            }
            if !ok {
                return Err(LogError::NoSpace);
            }
        }
        let sb = self.xl.sb.clone();
        {
            let ip = self.xl.inode_mut(self.tp, ino)?;
            if be32(ip, 16) != 0 || be32(ip, DI_NEXT_UNLINKED) != NULLAGINO {
                return Err(LogError::Corrupt("ifree: inode is linked or on an unlinked list"));
            }
            if be64(ip, 64) != 0 {
                return Err(LogError::Corrupt("ifree: inode still owns blocks"));
            }
            fill_free_inode(ip, &sb);
        }
        self.xl.log_inode(self.tp, ino)?;
        let mut nr = rec;
        nr.free |= 1u64 << slot;
        nr.freecount += 1;
        let (ob, nb) = (inobt_rec_bytes(&rec), inobt_rec_bytes(&nr));
        if nr.free == ALL_FREE {
            return self.chunk_free(agno, &g, &rec);
        }
        self.rec_replace(agno, Tree::Ino, &ob, &nb)?;
        if self.xl.ino_break != 1 {
            if rec.freecount == 0 {
                self.bt_insert(agno, Tree::Fino, &nb)?;
            } else {
                self.rec_replace(agno, Tree::Fino, &ob, &nb)?;
            }
        }
        self.agi_add(agno, AGI_FREECOUNT, 1)
    }

    /// Release a chunk all of whose inodes are free (`rec` is its record before the last free).
    fn chunk_free(&mut self, agno: u32, g: &Geo, rec: &InobtRec) -> Result<()> {
        let ob = inobt_rec_bytes(rec);
        self.bt_delete(agno, Tree::Ino, &ob)?;
        if rec.freecount > 0 && self.xl.ino_break != 1 {
            self.bt_delete(agno, Tree::Fino, &ob)?;
        }
        self.agi_add(agno, AGI_COUNT, -(rec.count as i64))?;
        self.agi_add(agno, AGI_FREECOUNT, -(rec.freecount as i64))?;
        let nw = self.agi_get(agno, AGI_NEWINO)?;
        if nw >= rec.startino && nw < rec.startino + INODES_PER_CHUNK {
            self.agi_set(agno, AGI_NEWINO, NULLAGINO)?;
        }
        // the runs of present inodes are the extents to give back
        let base = rec.startino / g.inopb;
        let mut i = 0;
        while i < INODES_PER_CHUNK {
            if !rec.slot_present(i) {
                i += 1;
                continue;
            }
            let s = i;
            while i < INODES_PER_CHUNK && rec.slot_present(i) {
                i += 1;
            }
            let (b0, nb) = (base + s / g.inopb, (i - s) / g.inopb);
            for c in 0..nb / g.cl_blocks {
                let agbno = b0 + c * g.cl_blocks;
                for k in 0..g.cl_blocks * g.inopb {
                    let ino = self.xl.sb.make_ino(agno, agbno * g.inopb + k);
                    self.xl.inode_forget(self.tp, ino);
                }
                let d = self.xl.sb.agb_daddr(agno, agbno);
                self.xl.buf_inval(self.tp, d, g.cl_blocks * self.xl.sb.blocksize / 512, BLFT_DINO)?;
            }
            self.agfl_fix_soft(agno)?;
            self.rmap_unmap(agno, b0, nb, OWN_INODES, 0)?;
            self.free_now(agno, b0, nb)?;
            self.agfl_fix_soft(agno)?;
        }
        Ok(())
    }

    // ---- unlinked lists ----

    /// Put `ino` (link count 0) at the head of its AGI unlinked bucket.
    pub fn iunlink_insert(&mut self, ino: u64) -> Result<()> {
        let (agno, agino) = (self.xl.sb.ino_agno(ino), self.xl.sb.ino_agino(ino));
        self.xl.lock_ag(self.tp, agno)?;
        let off = AGI_UNLINKED + 4 * unlinked_bucket(agino) as usize;
        let head = self.agi_get(agno, off)?;
        if be32(self.xl.inode_mut(self.tp, ino)?, 16) != 0 || head == agino {
            return Err(LogError::Corrupt("iunlink: inode is linked or already listed"));
        }
        self.xl.log_inode_unlinked(self.tp, ino, head)?;
        self.agi_set(agno, off, agino)
    }

    /// Take `ino` off its bucket (it may sit anywhere in the chain).
    pub fn iunlink_remove(&mut self, ino: u64) -> Result<()> {
        let (agno, agino) = (self.xl.sb.ino_agno(ino), self.xl.sb.ino_agino(ino));
        self.xl.lock_ag(self.tp, agno)?;
        let off = AGI_UNLINKED + 4 * unlinked_bucket(agino) as usize;
        let head = self.agi_get(agno, off)?;
        let next = self.xl.inode_next_unlinked(ino)?;
        if head == agino {
            self.agi_set(agno, off, next)?;
        } else {
            let mut cur = head;
            let mut guard = 0;
            let pred = loop {
                if cur == NULLAGINO || guard > 100_000 {
                    return Err(LogError::Corrupt("iunlink: inode is not on its list"));
                }
                guard += 1;
                let cino = self.xl.sb.make_ino(agno, cur);
                let nx = self.xl.inode_next_unlinked(cino)?;
                if nx == agino {
                    break cino;
                }
                cur = nx;
            };
            self.xl.log_inode_unlinked(self.tp, pred, next)?;
        }
        self.xl.log_inode_unlinked(self.tp, ino, NULLAGINO)
    }
}

/// What the inode btrees and the AGI of one AG say, read from a device (an image, with or without
/// a replay overlay): all chunk records of both trees and the blocks they occupy.
#[derive(Debug, Clone)]
pub struct InoView {
    pub agi: Agi,
    pub recs: Vec<InobtRec>,
    pub frecs: Vec<InobtRec>,
    pub iblocks_used: u32,
    pub fblocks_used: u32,
}

impl InoView {
    pub fn read<B: BlockDev>(dev: &B, sb: &Superblock, agno: u32) -> core::result::Result<InoView, String> {
        let bs = sb.blocksize as usize;
        let mut s = vec![0u8; sb.sectsize as usize];
        dev.read(sb.agb_daddr(agno, 0) + 2, &mut s).map_err(|e| alloc::format!("agi read {:?}", e))?;
        let agi = Agi::parse(sb, agno, &s).map_err(|e| alloc::format!("agi {:?}", e))?;
        let mut v = InoView { agi: agi.clone(), recs: Vec::new(), frecs: Vec::new(), iblocks_used: 0, fblocks_used: 0 };
        for (kind, root, levels) in [(BtKind::Ino, agi.root, agi.level), (BtKind::Fino, agi.free_root, agi.free_level)] {
            if levels == 0 || root == 0 || root == NULLAGBLOCK {
                return Err(alloc::format!("{:?} has no root", kind));
            }
            let mut recs = Vec::new();
            let mut nblocks = 0;
            Self::walk(dev, sb, agno, kind, root, levels, &mut recs, &mut nblocks, bs)?;
            if kind == BtKind::Ino {
                v.recs = recs;
                v.iblocks_used = nblocks;
            } else {
                v.frecs = recs;
                v.fblocks_used = nblocks;
            }
        }
        Ok(v)
    }

    #[allow(clippy::too_many_arguments)]
    fn walk<B: BlockDev>(dev: &B, sb: &Superblock, agno: u32, kind: BtKind, agbno: u32, levels: u32, out: &mut Vec<InobtRec>, nblocks: &mut u32, bs: usize) -> core::result::Result<(), String> {
        let mut buf = vec![0u8; bs];
        dev.read(sb.agb_daddr(agno, agbno), &mut buf).map_err(|e| alloc::format!("btree read {:?}", e))?;
        let b = SBlock::parse(sb, kind, agno, agbno, &buf).map_err(|e| alloc::format!("{:?} block {}: {:?}", kind, agbno, e))?;
        if b.hdr.level as u32 != levels - 1 {
            return Err(alloc::format!("{:?} block {} level", kind, agbno));
        }
        *nblocks += 1;
        for i in 0..b.numrecs() {
            if b.is_leaf() {
                out.push(b.inobt_rec(i));
            } else {
                Self::walk(dev, sb, agno, kind, b.node_ptr(i), levels - 1, out, nblocks, bs)?;
            }
        }
        Ok(())
    }

    pub fn icount(&self) -> u64 {
        self.recs.iter().map(|r| r.count as u64).sum()
    }
    pub fn ifree(&self) -> u64 {
        self.recs.iter().map(|r| r.freecount as u64).sum()
    }

    /// Structural checks: record sanity and order, the AGI counters, the free-inode btree equal to
    /// the records with free inodes, the btree block counts (with inobtcount).
    pub fn verify(&self, sb: &Superblock) -> core::result::Result<(), String> {
        let ag_inodes = sb.ag_blocks(self.agi.seqno) as u64 * sb.inopblock as u64;
        let mut prev: Option<u32> = None;
        for r in &self.recs {
            if r.startino % INODES_PER_CHUNK != 0 || r.startino as u64 + 64 > ag_inodes + 64 {
                return Err(alloc::format!("record at {} misaligned or outside the AG", r.startino));
            }
            if !rec_consistent(r) {
                return Err(alloc::format!("record {:?} inconsistent", r));
            }
            if prev.map_or(false, |p| p >= r.startino) {
                return Err(alloc::format!("records out of order at {}", r.startino));
            }
            prev = Some(r.startino);
        }
        if self.icount() != self.agi.count as u64 || self.ifree() != self.agi.freecount as u64 {
            return Err(alloc::format!("agi count/freecount {}/{} but records say {}/{}", self.agi.count, self.agi.freecount, self.icount(), self.ifree()));
        }
        let want: Vec<InobtRec> = self.recs.iter().filter(|r| r.freecount > 0).copied().collect();
        if want != self.frecs {
            return Err(alloc::format!("finobt differs from the inobt records with free inodes ({} vs {})", self.frecs.len(), want.len()));
        }
        if sb.features_ro_compat & RO_COMPAT_INOBTCNT != 0 && (self.agi.iblocks != self.iblocks_used || self.agi.fblocks != self.fblocks_used) {
            return Err(alloc::format!("agi iblocks/fblocks {}/{} but the trees have {}/{}", self.agi.iblocks, self.agi.fblocks, self.iblocks_used, self.fblocks_used));
        }
        Ok(())
    }
}
