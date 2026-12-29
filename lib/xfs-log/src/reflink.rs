//! Shared blocks (reflink): the refcount btree, reverse mappings that overlap, and the three changes a
//! file with shared blocks needs: `clone_step` (map a block of one file into another), `release` (unmap
//! without freeing what another file still maps) and `unshare` (a private copy before a write).
//!
//! Written from the public XFS book ("Reference Count B+tree", "Reverse-Mapping B+tree") and checked with
//! `xfs_repair -n`. No Linux or xfsprogs source was read.
//!
//! Model. A block without a record in the refcount tree has one mapping. Each transaction here changes one
//! piece of a file: a range inside one extent whose blocks all have the same count. The mapping, its
//! reverse mapping and the count change in that one transaction, so this writer logs no refcount intent, and
//! has none of the staging extents of the book's copy-on-write: a copy that did not commit was never
//! allocated. What Linux left of either is finished by recovery (`Alloc::refc_work`) and `free_staging`.
//! A file that has or had shared blocks carries DIFLAG2_REFLINK; the allocator takes the paths
//! below for such files only.
use crate::defer::*;
use crate::space::*;
use crate::*;
use alloc::vec::Vec;
use xfs_core::allocfmt::*;
use xfs_core::btree::SBLOCK_HDR_SIZE;
use xfs_core::feature::RO_COMPAT_REFLINK;
use xfs_core::inode::DIFLAG2_REFLINK;
use xfs_core::sb::NULLAGBLOCK;
use xfs_core::util::*;

/// Log reservation of a step: the base of a data transaction, and the blocks of the refcount tree.
const RES: u32 = 65536 + 32768;
/// Blocks one `unshare` transaction copies.
const COPY_BLOCKS: u64 = 64;
/// Bytes of one request of such a copy: what the kernel's memory reserve serves in one piece.
const COPY_IO: usize = 32 << 10;
/// Pieces of the destination that one `clone_piece` unmaps.
const CLONE_PIECES: u32 = 16;

/// Whether the file has the flag of files with shared blocks.
pub fn is_reflink<D: LogDev>(xl: &XLog<D>, ino: u64) -> Result<bool> {
    if xl.sb.features_ro_compat & RO_COMPAT_REFLINK == 0 {
        return Ok(false);
    }
    Ok(be64(&xl.inode_view(ino)?, 120) & DIFLAG2_REFLINK != 0)
}

/// How many mappings block `b` of AG `agno` has, and for how many blocks from it on that holds.
pub fn refc_at<D: LogDev>(xl: &XLog<D>, agno: u32, b: u32) -> Result<(u32, u32)> {
    let sb = &xl.sb;
    let end = sb.ag_blocks(agno);
    if b >= end {
        return Err(LogError::Corrupt("refcount of a block outside the AG"));
    }
    if sb.features_ro_compat & RO_COMPAT_REFLINK == 0 {
        return Ok((1, end - b));
    }
    let t = Tree::Refc;
    let mut agf = [0u8; 512];
    xl.read_cached(sb.agb_daddr(agno, 0) + 1, &mut agf)?;
    let (mut cur, levels) = (be32(&agf, AGF_REFC_ROOT), be32(&agf, AGF_REFC_LEVEL));
    if levels == 0 || levels > 12 {
        return Err(LogError::Corrupt("refcount btree root"));
    }
    // the next record can be in the next leaf: its start is a key on the way down
    let mut next = end;
    let mut buf = Vec::new();
    buf.try_reserve_exact(sb.blocksize as usize).map_err(|_| LogError::NoMemory)?;
    buf.resize(sb.blocksize as usize, 0);
    for lvl in (0..levels).rev() {
        if cur == 0 || cur == NULLAGBLOCK || cur >= end {
            return Err(LogError::Corrupt("refcount btree block outside the AG"));
        }
        xl.read_cached(sb.agb_daddr(agno, cur), &mut buf)?;
        let n = numrecs(&buf);
        if be32(&buf, 0) != t.magic() || level(&buf) as u32 != lvl || n > max_entries(t, &buf) || (n == 0 && levels > 1) {
            return Err(LogError::Corrupt("refcount btree block"));
        }
        let size = if lvl == 0 { t.rec_size() } else { t.key_size() };
        let start = |i: usize| be32(&buf, SBLOCK_HDR_SIZE + i * size);
        let i = (0..n).take_while(|&i| start(i) <= b).count();
        if i < n {
            next = next.min(start(i));
        }
        if lvl > 0 {
            cur = ptr_at(t, &buf, i.saturating_sub(1));
        } else if i > 0 {
            let r = rec_at(t, &buf, i - 1);
            let (rl, refs) = (be32(r, 4), be32(r, 8));
            let e = start(i - 1) as u64 + rl as u64;
            if e > next as u64 || refs < 2 {
                return Err(LogError::Corrupt("refcount record"));
            }
            if b as u64 >= e {
                break;
            }
            return Ok((refs, e as u32 - b));
        }
    }
    Ok((1, next - b))
}

/// Blocks the refcount trees can take for one change of a count: three inserts, each a split per level and a new root.
pub(crate) fn refc_blocks<D: LogDev>(xl: &XLog<D>, agno: u32) -> Result<u64> {
    let mut agf = [0u8; 512];
    xl.read_cached(xl.sb.agb_daddr(agno, 0) + 1, &mut agf)?;
    Ok(be32(&agf, AGF_REFC_LEVEL).min(12) as u64 + 3 + 3)
}

impl<'a, D: LogDev> Alloc<'a, D> {
    /// Whether (`owner`, packed offset) is file data whose blocks other files may map too.
    pub(crate) fn may_share(&self, owner: u64, off: u64) -> bool {
        !special_owner(owner) && off & (RMAP_ATTR_FORK | RMAP_BMBT_BLOCK) == 0 && is_reflink(self.xl, owner).unwrap_or(false)
    }

    pub(crate) fn refc_get_block(&mut self, agno: u32) -> Result<u32> {
        // (not `alloc_in_ag`: it gives up when the smallest free record is busy, and here there is no other AG to go to)
        self.agfl_fix_soft(agno)?;
        let (rec, b) = self.take_free_block(agno)?;
        self.carve(agno, &rec, b, 1)?;
        self.rmap_map(agno, b, 1, OWN_REFC, 0)?;
        self.agf_add(agno, AGF_REFCBLKS, 1)?;
        Ok(b)
    }

    pub(crate) fn refc_free_block(&mut self, agno: u32, agbno: u32) -> Result<()> {
        self.agfl_fix_soft(agno)?;
        self.rmap_unmap(agno, agbno, 1, OWN_REFC, 0)?;
        self.free_now(agno, agbno, 1)?;
        self.agfl_fix_soft(agno)?;
        self.agf_add(agno, AGF_REFCBLKS, -1)?;
        let d = self.xl.sb.agb_daddr(agno, agbno);
        let bb = self.xl.sb.blocksize / 512;
        self.xl.buf_inval(self.tp, d, bb, BLFT_BTREE)
    }

    /// The blocks [s, s + l), which all have `old` mappings, have `new` now.
    pub fn refc_set(&mut self, agno: u32, s: u32, l: u32, old: u32, new: u32) -> Result<()> {
        const T: Tree = Tree::Refc;
        let (refs, n) = refc_at(self.xl, agno, s)?;
        if refs != old || n < l || l == 0 || new == 0 {
            return Err(LogError::Corrupt("refcount: not the count that is there"));
        }
        self.agfl_fix_soft(agno)?;
        let (mut ns, mut nl) = (s, l);
        let (mut head, mut tail) = (None, None);
        if old > 1 {
            let r = self.rec_le(agno, T, &s.to_be_bytes())?.ok_or(LogError::Corrupt("refcount record"))?;
            let (rs, rl) = (be32(&r, 0), be32(&r, 4));
            self.bt_delete(agno, T, &r)?;
            if rs < s {
                head = Some(refc_rec(rs, s - rs, old));
            }
            if s + l < rs + rl {
                tail = Some(refc_rec(s + l, rs + rl - s - l, old));
            }
        }
        if new > 1 {
            // neighbours with the same count are one record
            if head.is_none() && s > 0 {
                if let Some(r) = self.rec_le(agno, T, &(s - 1).to_be_bytes())? {
                    if be32(&r, 0) + be32(&r, 4) == s && be32(&r, 8) == new {
                        self.bt_delete(agno, T, &r)?;
                        ns = be32(&r, 0);
                        nl += be32(&r, 4);
                    }
                }
            }
            if tail.is_none() {
                if let Some(r) = self.rec_ge(agno, T, &(s + l).to_be_bytes())? {
                    if be32(&r, 0) == s + l && be32(&r, 8) == new {
                        self.bt_delete(agno, T, &r)?;
                        nl += be32(&r, 4);
                    }
                }
            }
            self.bt_insert(agno, T, &refc_rec(ns, nl, new))?;
        }
        for r in [head, tail].into_iter().flatten() {
            self.bt_insert(agno, T, &r)?;
        }
        Ok(())
    }

    /// The staging extent `e` comes (`add`) or goes: its record in the refcount tree alone.
    pub fn refc_staging(&mut self, e: Extent, add: bool) -> Result<()> {
        const T: Tree = Tree::Refc;
        const BAD: LogError = LogError::Corrupt("refcount: staging extent");
        let (s, end) = (e.agbno | REFC_COW, (e.agbno | REFC_COW) as u64 + e.len as u64);
        self.agfl_fix_soft(e.agno)?;
        // the record at or before the start, and the one after it
        let left = self.rec_le(e.agno, T, &s.to_be_bytes())?.filter(|r| be32(r, 0) & REFC_COW != 0);
        let lend = left.as_ref().map_or(0, |r| be32(r, 0) as u64 + be32(r, 4) as u64);
        if left.as_ref().is_some_and(|r| be32(r, 8) != 1) {
            return Err(BAD);
        }
        if !add {
            let r = left.filter(|_| end <= lend).ok_or(BAD)?;
            let rs = be32(&r, 0);
            self.bt_delete(e.agno, T, &r)?;
            if rs < s {
                self.bt_insert(e.agno, T, &refc_rec(rs, s - rs, 1))?;
            }
            if end < lend {
                self.bt_insert(e.agno, T, &refc_rec(end as u32, (lend - end) as u32, 1))?;
            }
            return Ok(());
        }
        let right = self.rec_ge(e.agno, T, &s.to_be_bytes())?;
        if lend > s as u64 || right.as_ref().is_some_and(|r| (be32(r, 0) as u64) < end) {
            return Err(BAD);
        }
        let (mut ns, mut nl) = (s, e.len);
        if let Some(r) = left.filter(|_| lend == s as u64) {
            self.bt_delete(e.agno, T, &r)?;
            ns = be32(&r, 0);
            nl += be32(&r, 4);
        }
        if let Some(r) = right.filter(|r| be32(r, 0) as u64 == end && be32(r, 8) == 1) {
            self.bt_delete(e.agno, T, &r)?;
            nl += be32(&r, 4);
        }
        self.bt_insert(e.agno, T, &refc_rec(ns, nl, 1))
    }

    /// The record that maps `block` to file offset `off` of `owner`. Records of other files can start
    /// anywhere before the block, so the search goes by the high keys.
    fn rmap_find(&mut self, agno: u32, block: u32, owner: u64, off: u64) -> Result<Option<Vec<u8>>> {
        const T: Tree = Tree::Rmap;
        let root = self.agf_get(agno, 16 + 4 * T.idx())?;
        let levels = self.agf_get(agno, AGF_LEVEL + 4 * T.idx())?;
        if levels == 0 || levels > 12 {
            return Err(LogError::Corrupt("btree root"));
        }
        let mut stack: Vec<(u32, u32)> = Vec::new();
        try_push(&mut stack, (root, levels - 1))?;
        while let Some((b, lvl)) = stack.pop() {
            let b = self.load(agno, T, b)?;
            if level(&b) as u32 != lvl {
                return Err(LogError::Corrupt("btree level"));
            }
            for i in 0..numrecs(&b) {
                if lvl > 0 {
                    let k = key_at(T, &b, i);
                    if be32(k, 0) <= block && be32(k, 20) >= block {
                        try_push(&mut stack, (ptr_at(T, &b, i), lvl - 1))?;
                    }
                    continue;
                }
                let r = rec_at(T, &b, i);
                let (s, l, o) = (be32(r, 0), be32(r, 4), be64(r, 16));
                if s <= block && ((block - s) < l) && be64(r, 8) == owner && o & (RMAP_ATTR_FORK | RMAP_BMBT_BLOCK) == 0 && (o & RMAP_OFF_MASK) + (block - s) as u64 == off & RMAP_OFF_MASK {
                    return Ok(Some(r.to_vec()));
                }
            }
        }
        Ok(None)
    }

    /// `rmap_map` for a file with shared blocks: other files' records may overlap the new one.
    pub fn rmap_map_shared(&mut self, agno: u32, start: u32, len: u32, owner: u64, off: u64) -> Result<()> {
        let fo = off & RMAP_OFF_MASK;
        if self.rmap_find(agno, start, owner, fo)?.is_some() {
            return Err(LogError::Corrupt("rmap: mapping is there already"));
        }
        let mut nrec = rmap_rec(start, len, owner, off);
        if start > 0 && fo > 0 {
            if let Some(l) = self.rmap_find(agno, start - 1, owner, fo - 1)? {
                if Self::mergeable(&l, &nrec) {
                    self.bt_delete(agno, Tree::Rmap, &l)?;
                    nrec = rmap_rec(be32(&l, 0), be32(&l, 4) + len, owner, be64(&l, 16));
                }
            }
        }
        let after = rmap_rec(start + len, 1, owner, fo + len as u64);
        if let Some(r) = self.rec_ge(agno, Tree::Rmap, &Tree::Rmap.lowkey_arr(&after))? {
            if Self::mergeable(&nrec, &r) {
                self.bt_delete(agno, Tree::Rmap, &r)?;
                nrec = rmap_rec(be32(&nrec, 0), be32(&nrec, 4) + be32(&r, 4), owner, be64(&nrec, 16));
            }
        }
        self.bt_insert(agno, Tree::Rmap, &nrec)
    }

    /// `rmap_unmap` for a file with shared blocks.
    pub(crate) fn rmap_unmap_shared(&mut self, agno: u32, start: u32, len: u32, owner: u64, off: u64) -> Result<()> {
        let c = self.rmap_find(agno, start, owner, off)?.ok_or(LogError::Corrupt("rmap: unmap of an unmapped range"))?;
        let (cs, cl, cf) = (be32(&c, 0), be32(&c, 4), be64(&c, 16));
        let (end, cend) = (start as u64 + len as u64, cs as u64 + cl as u64);
        if end > cend {
            return Err(LogError::Corrupt("rmap: unmap does not match a record"));
        }
        self.bt_delete(agno, Tree::Rmap, &c)?;
        if start > cs {
            self.bt_insert(agno, Tree::Rmap, &rmap_rec(cs, start - cs, owner, cf))?;
        }
        if end < cend {
            let roff = (cf & RMAP_FLAGS) | ((cf & RMAP_OFF_MASK) + (end - cs as u64));
            self.bt_insert(agno, Tree::Rmap, &rmap_rec(end as u32, (cend - end) as u32, owner, roff))?;
        }
        Ok(())
    }

    /// One mapping of `ino` less for the shared blocks `p` (file offset `p.off`): they stay allocated.
    fn drop_shared(&mut self, ino: u64, p: &Ext, refs: u32) -> Result<()> {
        let (ag, bno) = (self.xl.sb.fsb_agno(p.fsb), self.xl.sb.fsb_agbno(p.fsb));
        self.agfl_fix_soft(ag)?;
        self.rmap_unmap(ag, bno, p.len, ino, rmap_pack(p.off, if p.unw { RMAP_UNWRITTEN } else { 0 }))?;
        self.refc_set(ag, bno, p.len, refs, refs - 1)
    }
}

/// Give back the staging extents: blocks Linux had allocated for copies when it stopped. No file maps them. Done before the
/// first change of a mount; returns how many there were. (This writer makes none.)
pub fn free_staging<D: LogDev>(xl: &mut XLog<D>) -> Result<u32> {
    let mut n = 0;
    if xl.sb.features_ro_compat & RO_COMPAT_REFLINK == 0 {
        return Ok(0);
    }
    for ag in 0..xl.sb.agcount {
        loop {
            let blocks = crate::resv::convert_step_min(xl)? + refc_blocks(xl, ag)?;
            let mut tp = xl.trans_alloc_blocks(RES, blocks, Resv::Free)?;
            let mut a = Alloc::new(xl, &mut tp);
            a.xl.lock_ag(a.tp, ag)?;
            let Some(r) = a.rec_ge(ag, Tree::Refc, &REFC_COW.to_be_bytes())? else {
                drop(a);
                xl.trans_cancel(tp)?;
                break;
            };
            let e = Extent { agno: ag, agbno: be32(&r, 0) & !REFC_COW, len: be32(&r, 4) };
            if e.len == 0 || e.agbno as u64 + e.len as u64 > a.xl.sb.ag_blocks(ag) as u64 {
                drop(a);
                xl.trans_cancel(tp)?;
                return Err(LogError::Corrupt("refcount: staging extent"));
            }
            // the record goes with the intents of the rest: a crash leaves the extent as it was, or work for recovery
            let mut d = Dfops::new();
            d.carry = (blocks, Resv::Free);
            a.refc_staging(e, false)?;
            d.rmap(RmapOp::Unmap, e, OWN_COW, 0)?;
            d.free(e)?;
            a.finish(&mut d)?;
            drop(a);
            xl.trans_commit(tp)?;
            n += 1;
        }
    }
    Ok(n)
}

/// The first mapped piece of [off, end) with one count for all its blocks, and that count.
fn piece<D: LogDev>(xl: &XLog<D>, fk: &Fork, off: u64, end: u64) -> Result<Option<(Ext, u32)>> {
    let Some(e) = fk.exts.get(fk.exts.partition_point(|e| e.end() <= off)).filter(|e| off < end && e.off < end) else { return Ok(None) };
    let s = e.off.max(off);
    let fsb = e.fsb + (s - e.off);
    let (refs, n) = refc_at(xl, xl.sb.fsb_agno(fsb), xl.sb.fsb_agbno(fsb))?;
    let len = (e.end().min(end) - s).min(n as u64) as u32;
    Ok(Some((Ext { off: s, fsb, len, unw: e.unw }, refs)))
}

/// Unmap [off, off + len) of a file with shared blocks: a block that another mapping uses stays, the others
/// are freed. One piece per transaction, so a crash leaves a part of the range mapped.
pub fn release<D: LogDev>(xl: &mut XLog<D>, ino: u64, off: u64, len: u64) -> Result<()> {
    release_some(xl, ino, off, off.saturating_add(len), u32::MAX).map(|_| ())
}

/// `release` of at most `max` pieces of [off, end). Up to where nothing is mapped now.
fn release_some<D: LogDev>(xl: &mut XLog<D>, ino: u64, off: u64, end: u64, max: u32) -> Result<u64> {
    let mut at = off;
    let mut n = 0;
    loop {
        let (f0, _) = load_ro(xl, ino)?;
        let Some((p, refs)) = piece(xl, &f0, at, end)? else { return Ok(end) };
        if n == max {
            return Ok(p.off);
        }
        n += 1;
        let res = fork_res(xl, ino, RES, 4)?;
        let blocks = crate::resv::data_unmap(xl, ino, 1)? + refc_blocks(xl, xl.sb.fsb_agno(p.fsb))?;
        let mut tp = xl.trans_alloc_blocks(res, blocks, Resv::Free)?;
        let mut d = Dfops::new();
        let mut fk = load(xl, &mut tp, ino)?;
        let mut a = Alloc::new(xl, &mut tp);
        lock_fork_ags(&mut a, ino, &fk, &[(p.off, p.len as u64)])?;
        if refs > 1 {
            fk.cut(p.off, p.len as u64)?;
            a.drop_shared(ino, &p, refs)?;
        } else {
            unmap_range(&mut a, &mut d, ino, &mut fk, p.off, p.len as u64)?;
        }
        store(&mut a, &mut d, ino, &mut fk, -(p.len as i64))?;
        a.finish(&mut d)?;
        drop(a);
        xl.trans_commit(tp)?;
        at = p.end();
    }
}

/// Give the file private copies of its shared blocks in [off, off + len). The copy is on the device before
/// the transaction that maps it, and what the file reads does not change. NoSpace leaves a part done.
pub fn unshare<D: LogDev>(xl: &mut XLog<D>, ino: u64, off: u64, len: u64) -> Result<()> {
    let Some(at) = first_shared(xl, ino, off, len)? else { return Ok(()) };
    let mut buf: Vec<u8> = Vec::new();
    let n = COPY_BLOCKS as usize * xl.sb.blocksize as usize;
    buf.try_reserve_exact(n).map_err(|_| LogError::NoMemory)?;
    buf.resize(n, 0);
    unshare_with(xl, ino, at, off.saturating_add(len) - at, &mut buf, Resv::Normal)
}

/// The first block of [off, off + len) that another mapping uses too.
pub fn first_shared<D: LogDev>(xl: &XLog<D>, ino: u64, off: u64, len: u64) -> Result<Option<u64>> {
    first_shared_in(xl, &load_ro(xl, ino)?.0, off, len)
}

/// `first_shared` for a fork that is loaded already.
pub fn first_shared_in<D: LogDev>(xl: &XLog<D>, fk: &Fork, off: u64, len: u64) -> Result<Option<u64>> {
    let (mut at, end) = (off, off.saturating_add(len));
    while let Some((p, refs)) = piece(xl, fk, at, end)? {
        if refs > 1 {
            return Ok(Some(p.off));
        }
        at = p.end();
    }
    Ok(None)
}

/// `unshare` through the caller's buffer, a block or more: it allocates no memory for the data. `Resv::Pool`: for data that was
/// accepted already; it leaves what is set aside for the conversion of other such data.
pub fn unshare_with<D: LogDev>(xl: &mut XLog<D>, ino: u64, off: u64, len: u64, buf: &mut [u8], kind: Resv) -> Result<()> {
    let (bs, end) = (xl.sb.blocksize as usize, off.saturating_add(len));
    let mut at = off;
    loop {
        let (f0, _) = load_ro(xl, ino)?;
        let Some((p, refs)) = piece(xl, &f0, at, end)? else { return Ok(()) };
        if refs == 1 {
            at = p.end();
            continue;
        }
        if p.unw {
            return Err(LogError::Corrupt("refcount: an unwritten block with two owners"));
        }
        let want = (p.len as u64).min((buf.len() / bs) as u64).min(COPY_BLOCKS) as u32;
        if want == 0 {
            return Err(LogError::Invalid("unshare: buffer"));
        }
        let from = xl.sb.fsb_daddr(p.fsb);
        for (i, b) in buf[..want as usize * bs].chunks_mut(COPY_IO).enumerate() {
            xl.dev.read(from + (i * COPY_IO / 512) as u64, b)?;
        }
        let res = fork_res(xl, ino, RES, 4)?;
        let ag = xl.sb.fsb_agno(p.fsb);
        let blocks = crate::resv::data_map_exts(xl, ino, want as u64, 3)? + refc_blocks(xl, ag)?;
        if kind == Resv::Pool && !xl.avail_at_least(kind, blocks + xl.set_aside)? {
            return Err(LogError::NoSpace);
        }
        let mut tp = xl.trans_alloc_blocks(res, blocks, kind)?;
        let mut d = Dfops::new();
        let mut fk = load(xl, &mut tp, ino)?;
        fk.reserve(3)?;
        let mut a = Alloc::new(xl, &mut tp);
        lock_fork_ags(&mut a, ino, &fk, &[(p.off, want as u64)])?;
        let owner = Owner::File { ino, off: p.off, flags: 0 };
        let pref = a.xl.sb.ino_agno(ino);
        let Some(n) = a.alloc_vextent(&mut d, pref, &Req { minlen: 1, maxlen: want, near: None, exact: false, owner })? else {
            drop(a);
            xl.trans_cancel(tp)?;
            return Err(LogError::NoSpace);
        };
        let new = Ext { off: p.off, fsb: ((n.agno as u64) << a.xl.sb.agblklog) | n.agbno as u64, len: n.len, unw: false };
        let daddr = a.xl.sb.fsb_daddr(new.fsb);
        let mut io = buf[..n.len as usize * bs].chunks(COPY_IO).enumerate();
        if let Err(e) = io.try_for_each(|(i, b)| a.xl.dev.write(daddr + (i * COPY_IO / 512) as u64, b, false, false)) {
            // nothing maps the new blocks yet: back to the free space, the file is as it was
            a.free_extent(&mut d, n, owner)?;
            a.finish(&mut d)?;
            drop(a);
            xl.trans_commit(tp)?;
            return Err(e);
        }
        a.xl.dev.mark();
        fk.cut(p.off, n.len as u64)?;
        a.drop_shared(ino, &Ext { len: n.len, ..p }, refs)?;
        fk.insert(new)?;
        store(&mut a, &mut d, ino, &mut fk, 0)?;
        a.finish(&mut d)?;
        drop(a);
        xl.trans_commit(tp)?;
        at = new.end();
    }
}

/// Both files have shared blocks from now on.
fn set_flags<D: LogDev>(a: &mut Alloc<D>, src: u64, dst: u64) -> Result<()> {
    for ino in [src, dst] {
        let ip = a.xl.inode_mut(a.tp, ino)?;
        let fl = be64(ip, 120);
        if fl & DIFLAG2_REFLINK == 0 {
            ip[120..128].copy_from_slice(&(fl | DIFLAG2_REFLINK).to_be_bytes());
            a.xl.log_inode(a.tp, ino)?;
        }
    }
    Ok(())
}

/// Map the block at `sfb` of `src`, and up to `n` in all, at `dfb` of `dst`, where nothing is mapped. Holes and
/// unwritten blocks are skipped: they read as zeros in both. Returns the blocks done.
pub fn clone_step<D: LogDev>(xl: &mut XLog<D>, src: u64, sfb: u64, dst: u64, dfb: u64, n: u64) -> Result<u64> {
    let (f0, _) = load_ro(xl, src)?;
    let Some((p, refs)) = piece(xl, &f0, sfb, sfb + n)? else { return Ok(n) };
    if p.off > sfb {
        return Ok(p.off - sfb);
    }
    if p.unw {
        return Ok(p.len as u64);
    }
    if refs >= REFC_MAX {
        return Err(LogError::Unsupported("a block shared by too many files"));
    }
    let (ag, bno) = (xl.sb.fsb_agno(p.fsb), xl.sb.fsb_agbno(p.fsb));
    let res = fork_res(xl, dst, RES, 4)?;
    // (no data block is taken: the trees' blocks alone)
    let blocks = crate::resv::data_convert(xl, dst, 1)? + refc_blocks(xl, ag)?;
    let mut tp = xl.trans_alloc_blocks(res, blocks, Resv::Normal)?;
    let mut d = Dfops::new();
    let mut fk = load(xl, &mut tp, dst)?;
    fk.reserve(1)?;
    fk.insert(Ext { off: dfb, ..p })?;
    let mut a = Alloc::new(xl, &mut tp);
    lock_fork_ags(&mut a, dst, &fk, &[(dfb, p.len as u64)])?;
    set_flags(&mut a, src, dst)?;
    a.refc_set(ag, bno, p.len, refs, refs + 1)?;
    a.rmap_map(ag, bno, p.len, dst, rmap_pack(dfb, 0))?;
    store(&mut a, &mut d, dst, &mut fk, p.len as i64)?;
    a.finish(&mut d)?;
    drop(a);
    xl.trans_commit(tp)?;
    Ok(p.len as u64)
}

/// Make the first blocks of [dfb, dfb + n) of `dst` what the blocks from `sfb` on are in `src`: the same blocks, or a hole where
/// `src` has nothing written. Works on one piece of `src` and few of `dst`, so that the caller's lock is not held for long. The
/// data of both must be on the disk. Returns the blocks done, at least one; a refusal for space or for the count comes before
/// `dst` loses anything there.
pub fn clone_piece<D: LogDev>(xl: &mut XLog<D>, src: u64, sfb: u64, dst: u64, dfb: u64, n: u64) -> Result<u64> {
    let (fs, _) = load_ro(xl, src)?;
    let (p, refs) = match piece(xl, &fs, sfb, sfb + n)? {
        Some((p, refs)) if p.off == sfb && !p.unw => (p, refs),
        x => {
            let n = x.map_or(n, |(p, _)| if p.off > sfb { p.off - sfb } else { p.len as u64 });
            return Ok(release_some(xl, dst, dfb, dfb + n, CLONE_PIECES)? - dfb);
        }
    };
    let n = p.len as u64;
    let (fd, _) = load_ro(xl, dst)?;
    if let Some(e) = fd.lookup(dfb).filter(|e| !e.unw && e.fsb + (dfb - e.off) == p.fsb) {
        return Ok(n.min(e.end() - dfb));
    }
    if refs >= REFC_MAX {
        return Err(LogError::Unsupported("a block shared by too many files"));
    }
    let need = crate::resv::data_unmap(xl, dst, 1)? + crate::resv::data_convert(xl, dst, 1)? + 2 * refc_blocks(xl, xl.sb.fsb_agno(p.fsb))?;
    if !xl.avail_at_least(Resv::Normal, need)? {
        return Err(LogError::NoSpace);
    }
    let n = release_some(xl, dst, dfb, dfb + n, CLONE_PIECES)? - dfb;
    // (the counts of the piece can have changed: `dst` may have had some of its blocks elsewhere)
    let mut done = 0;
    while done < n {
        done += clone_step(xl, src, sfb + done, dst, dfb + done, n - done)?;
    }
    Ok(n)
}

/// The first blocks of [dfb, dfb + n) of `dst` hold the same data as those from `sfb` on in `src`: let `dst` use the blocks of `src`
/// and give its own back. One transaction, so a crash or a refusal never changes what `dst` reads. What one of the two has not
/// written, and a block that too many files share, stays as it is. Returns the blocks done, at least one.
pub fn dedupe_piece<D: LogDev>(xl: &mut XLog<D>, src: u64, sfb: u64, dst: u64, dfb: u64, n: u64) -> Result<u64> {
    let Some((p, refs)) = piece(xl, &load_ro(xl, src)?.0, sfb, sfb + n)? else { return Ok(n) };
    if p.off > sfb {
        return Ok(p.off - sfb);
    }
    let n = p.len as u64;
    let Some((o, orefs)) = piece(xl, &load_ro(xl, dst)?.0, dfb, dfb + n)? else { return Ok(n) };
    if o.off > dfb {
        return Ok(o.off - dfb);
    }
    let n = n.min(o.len as u64);
    if p.unw || o.unw || o.fsb == p.fsb || refs >= REFC_MAX {
        return Ok(n);
    }
    // a file can have the blocks of the other one shifted: the old and the new ones of a transaction must not overlap
    let len = n.min(o.fsb.abs_diff(p.fsb)) as u32;
    let (old, new) = (Ext { len, ..o }, Ext { off: dfb, len, ..p });
    let (ag, bno) = (xl.sb.fsb_agno(new.fsb), xl.sb.fsb_agbno(new.fsb));
    let res = fork_res(xl, dst, RES + 32768, 6)?;
    let blocks = crate::resv::data_unmap(xl, dst, 1)? + crate::resv::data_convert(xl, dst, 1)? + refc_blocks(xl, ag)? + refc_blocks(xl, xl.sb.fsb_agno(old.fsb))?;
    let mut tp = xl.trans_alloc_blocks(res, blocks, Resv::Normal)?;
    let mut d = Dfops::new();
    let mut fk = load(xl, &mut tp, dst)?;
    fk.reserve(3)?;
    let mut a = Alloc::new(xl, &mut tp);
    lock_fork_ags_and(&mut a, dst, &fk, &[(dfb, len as u64)], Some(ag))?;
    set_flags(&mut a, src, dst)?;
    if orefs > 1 {
        fk.cut(dfb, len as u64)?;
        a.drop_shared(dst, &old, orefs)?;
    } else {
        unmap_range(&mut a, &mut d, dst, &mut fk, dfb, len as u64)?;
    }
    a.refc_set(ag, bno, len, refs, refs + 1)?;
    a.rmap_map(ag, bno, len, dst, rmap_pack(dfb, 0))?;
    fk.insert(new)?;
    store(&mut a, &mut d, dst, &mut fk, 0)?;
    a.finish(&mut d)?;
    drop(a);
    xl.trans_commit(tp)?;
    Ok(len as u64)
}
