//! File data path over the block mapping (lane xfsbmap): a host page-cache model (pages are
//! filesystem blocks) with write / writeback / fsync, truncate, hole punch and fallocate.
//!
//! Ordering of new data against metadata (the choice, as in design section 2.3): **unwritten
//! first, then convert**. Writeback of a dirty range that has no blocks is
//!   1. one transaction chain that allocates the blocks as *unwritten* extents (alloc + bmap map +
//!      rmap through the deferred queue),
//!   2. the data written to the blocks (device writes, no flush),
//!   3. one transaction that converts the range to written and sets di_size.
//! The conversion is only in the log once its checkpoint is: that checkpoint starts with a cache
//! flush (PREFLUSH), which makes the data of step 2 durable first. A crash before step 3 leaves an
//! unwritten extent (reads as zeros), after it the data is there. Whatever the old content of the
//! blocks (another file's, a freed extent's), it is never visible through a written extent. The
//! "data before the size update" alternative (allocate written, write, set size) would leave a
//! written extent over stale blocks whenever the file is not being extended (holes inside the
//! file, rewritten ranges after punch), and needs the size trick for every case; unwritten extents
//! cover all of them with one rule, as Linux's own direct I/O path does.
//! An overwrite of already written blocks logs nothing: fsync = data, log force (PREFLUSH of its
//! checkpoint), cache flush.
//!
//! Shrinking: size first (one transaction), then the blocks (EFI/RUI chain). Punch and fallocate
//! are single chains. All sizes are multiples of the block size (no partial block to zero).
use crate::bmap::*;
use crate::defer::*;
use crate::space::*;
use crate::write::*;
use crate::*;
use alloc::collections::{BTreeMap, BTreeSet};
use alloc::vec;
use alloc::vec::Vec;
use xfs_core::util::{be16, be64};

const RES: u32 = 65536;

/// Reservation of a transaction that edits the fork of `ino`: the base plus the tree's blocks.
fn res_for<D: LogDev>(xl: &XLog<D>, ino: u64, extra: usize) -> Result<u32> {
    fork_res(xl, ino, RES, extra)
}
/// di_flags: preallocated extents (set by fallocate, cleared by truncate to zero).
pub const DIFLAG_PREALLOC: u16 = 1 << 1;

/// The state of every tracked file after one committed chain: (size in bytes, di_flags, extents).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Snap {
    pub files: BTreeMap<u64, (u64, u16, Vec<Ext>)>,
}

/// One block of file data written to the device.
#[derive(Debug, Clone, Copy)]
pub struct WRec {
    pub ino: u64,
    pub fb: u64,
    pub fsb: u64,
    pub gen: u64,
    /// Number of snapshots taken before the write: it precedes snapshot `w` (and is after `w - 1`).
    pub w: usize,
    /// The block's content is the pattern of (pino, pfb): the block itself unless it was moved here.
    pub pino: u64,
    pub pfb: u64,
}

/// Deliberate bugs for the matrix (each scenario must fail on its variant first).
#[derive(Debug, Clone, Copy, Default)]
pub struct Brk {
    /// Allocate as written extents, write the data afterwards, no conversion.
    pub written: bool,
    /// Convert (and set the size) before the data is written.
    pub convfirst: bool,
    /// Never convert: new data stays in unwritten extents.
    pub noconv: bool,
}

pub struct Files {
    pub bs: usize,
    pub inos: Vec<u64>,
    pat: fn(u64, u64, u64, usize) -> Vec<u8>,
    pages: BTreeMap<(u64, u64), (u64, Vec<u8>)>,
    dirty: BTreeSet<(u64, u64)>,
    /// In-core size in blocks.
    pub size: BTreeMap<u64, u64>,
    /// Blocks that hold user data (written, not punched or truncated away).
    user: BTreeSet<(u64, u64)>,
    pub snaps: Vec<Snap>,
    pub writes: Vec<WRec>,
    pub force_intents: bool,
    pub brk: Brk,
}

fn runs(v: &[u64]) -> Vec<(u64, u64)> {
    let mut out: Vec<(u64, u64)> = Vec::new();
    for &b in v {
        match out.last_mut() {
            Some(l) if l.0 + l.1 == b => l.1 += 1,
            _ => out.push((b, 1)),
        }
    }
    out
}

impl Files {
    pub fn new<D: LogDev>(xl: &mut XLog<D>, inos: &[u64], pat: fn(u64, u64, u64, usize) -> Vec<u8>) -> Result<Files> {
        let bs = xl.sb.blocksize as usize;
        let mut f = Files {
            bs,
            inos: inos.to_vec(),
            pat,
            pages: BTreeMap::new(),
            dirty: BTreeSet::new(),
            size: BTreeMap::new(),
            user: BTreeSet::new(),
            snaps: Vec::new(),
            writes: Vec::new(),
            force_intents: false,
            brk: Brk::default(),
        };
        for &i in inos {
            let (_, sz) = load_ro(xl, i)?;
            f.size.insert(i, sz / bs as u64);
        }
        f.record(xl)?;
        Ok(f)
    }

    fn record<D: LogDev>(&mut self, xl: &mut XLog<D>) -> Result<()> {
        let mut s = Snap::default();
        for &i in &self.inos {
            let (fk, sz) = load_ro(xl, i)?;
            let fl = be16(&xl.inode_view(i)?, 90);
            s.files.insert(i, (sz, fl, fk.exts));
        }
        self.snaps.push(s);
        Ok(())
    }

    /// Blocks the file may hold dirty data for.
    pub fn dirty_blocks(&self, ino: u64) -> Vec<u64> {
        self.dirty.range((ino, 0)..=(ino, u64::MAX)).map(|k| k.1).collect()
    }

    /// write(2) of one whole block: page cache only, no transaction.
    pub fn write(&mut self, ino: u64, fb: u64, gen: u64) {
        let data = (self.pat)(ino, fb, gen, self.bs);
        self.pages.insert((ino, fb), (gen, data));
        self.dirty.insert((ino, fb));
        self.user.insert((ino, fb));
        let s = self.size.entry(ino).or_insert(0);
        *s = (*s).max(fb + 1);
    }

    /// Content of block `fb` as a reader sees it: page cache, else the device through the fork.
    pub fn read_block<D: LogDev>(&self, xl: &XLog<D>, ino: u64, fb: u64) -> Result<Vec<u8>> {
        if let Some((_, d)) = self.pages.get(&(ino, fb)) {
            return Ok(d.clone());
        }
        let (fk, _) = load_ro(xl, ino)?;
        let mut out = vec![0u8; self.bs];
        if let Some(e) = fk.lookup(fb) {
            if !e.unw {
                xl.dev.read(xl.sb.fsb_daddr(e.fsb + (fb - e.off)), &mut out)?;
            }
        }
        Ok(out)
    }

    fn step_alloc<D: LogDev>(&mut self, xl: &mut XLog<D>, ino: u64, rs: &[(u64, u64)]) -> Result<()> {
        let res = res_for(xl, ino, rs.len())?;
        // the blocks of every hole in the ranges: the most this transaction can take (see resv.rs)
        let (f0, _) = load_ro(xl, ino)?;
        let holes: u64 = rs.iter().flat_map(|&(s, l)| f0.holes(s, l)).map(|(_, n)| n as u64).sum();
        let blocks = if holes == 0 { 0 } else { crate::resv::data_map(xl, ino, holes)? };
        let mut tp = xl.trans_alloc_blocks(res, blocks, Resv::Normal)?;
        let mut d = Dfops::new();
        d.force_after_intents = self.force_intents;
        let mut fk = load(xl, &mut tp, ino)?;
        let mut a = Alloc::new(xl, &mut tp);
        lock_fork_ags(&mut a, ino, &fk, &[])?;
        let (mut added, mut any, mut short) = (0, false, false);
        for &(s, l) in rs {
            if !fk.holes(s, l).is_empty() {
                any = true;
                let (n, sh) = alloc_range_p(&mut a, &mut d, ino, &mut fk, s, l, !self.brk.written)?;
                added += n;
                if sh {
                    short = true;
                    break;
                }
            }
        }
        if !any {
            drop(a);
            return xl.trans_cancel(tp);
        }
        store(&mut a, &mut d, ino, &mut fk, added)?;
        a.finish(&mut d)?;
        drop(a);
        xl.trans_commit(tp)?;
        self.record(xl)?;
        // what was mapped stays (unwritten, harmless); the rest of the range has no space
        if short { Err(LogError::NoSpace) } else { Ok(()) }
    }

    /// Forget the dirty pages of `ino` (a failed writeback: ENOSPC): the in-core size goes back
    /// to di_size.
    pub fn drop_dirty<D: LogDev>(&mut self, xl: &XLog<D>, ino: u64) -> Result<()> {
        self.drop_pages(ino, 0, u64::MAX);
        let (_, sz) = load_ro(xl, ino)?;
        self.size.insert(ino, sz / self.bs as u64);
        Ok(())
    }

    fn step_data<D: LogDev>(&mut self, xl: &mut XLog<D>, ino: u64, dirty: &[u64]) -> Result<()> {
        let (fk, _) = load_ro(xl, ino)?;
        let mut i = 0;
        while i < dirty.len() {
            let e = fk.lookup(dirty[i]).ok_or(LogError::Corrupt("writeback: block without a mapping"))?;
            let fsb = e.fsb + (dirty[i] - e.off);
            let mut j = i + 1;
            while j < dirty.len() && dirty[j] == dirty[j - 1] + 1 && dirty[j] < e.end() {
                j += 1;
            }
            let mut buf = Vec::with_capacity((j - i) * self.bs);
            for (k, &fb) in dirty[i..j].iter().enumerate() {
                let (gen, data) = &self.pages[&(ino, fb)];
                buf.extend_from_slice(data);
                self.writes.push(WRec { ino, fb, fsb: fsb + k as u64, gen: *gen, w: self.snaps.len(), pino: ino, pfb: fb });
            }
            xl.dev.write(xl.sb.fsb_daddr(fsb), &buf, false, false)?;
            i = j;
        }
        xl.dev.mark();
        for &fb in dirty {
            self.dirty.remove(&(ino, fb));
        }
        Ok(())
    }

    /// One transaction: convert the ranges to written (unless broken) and bring di_size up to the
    /// in-core size.
    fn step_convert<D: LogDev>(&mut self, xl: &mut XLog<D>, ino: u64, rs: &[(u64, u64)]) -> Result<()> {
        let res = res_for(xl, ino, rs.len())?;
        // the data is written already: converting it must work on a full disk
        let mut tp = xl.trans_alloc_blocks(res, crate::resv::data_convert(xl, ino, rs.len() as u64)?, Resv::Pool)?;
        let mut d = Dfops::new();
        let mut fk = load(xl, &mut tp, ino)?;
        let mut a = Alloc::new(xl, &mut tp);
        lock_fork_ags(&mut a, ino, &fk, rs)?;
        let mut changed = false;
        if !self.brk.noconv {
            for &(s, l) in rs {
                changed |= convert_range(&mut a, ino, &mut fk, s, l, false)?;
            }
        }
        let want = self.size[&ino] * self.bs as u64;
        let ip = a.xl.inode_mut(a.tp, ino)?;
        let size_changed = be64(ip, 56) != want;
        if size_changed {
            ip[56..64].copy_from_slice(&want.to_be_bytes());
        }
        if !changed && !size_changed {
            drop(a);
            return xl.trans_cancel(tp);
        }
        if changed {
            store(&mut a, &mut d, ino, &mut fk, 0)?;
            a.finish(&mut d)?;
        } else {
            a.xl.log_inode(a.tp, ino)?;
        }
        drop(a);
        xl.trans_commit(tp)?;
        self.record(xl)
    }

    /// Write back the dirty pages of `ino`.
    pub fn writeback<D: LogDev>(&mut self, xl: &mut XLog<D>, ino: u64) -> Result<()> {
        let dirty = self.dirty_blocks(ino);
        let rs = runs(&dirty);
        self.step_alloc(xl, ino, &rs)?;
        if self.brk.convfirst {
            self.step_convert(xl, ino, &rs)?;
            // another thread's fsync (or a space-driven push) forces the log in this window
            xl.log_force()?;
            self.step_data(xl, ino, &dirty)
        } else {
            self.step_data(xl, ino, &dirty)?;
            self.step_convert(xl, ino, &rs)
        }
    }

    /// fsync(2): write back, force the log (its checkpoint starts with a cache flush), flush the
    /// device (overwrites in place logged nothing). Checks the intent: every block holding user data
    /// is mapped and written.
    pub fn fsync<D: LogDev>(&mut self, xl: &mut XLog<D>, ino: u64) -> Result<()> {
        self.writeback(xl, ino)?;
        xl.log_force()?;
        xl.dev.flush()?;
        let (fk, sz) = load_ro(xl, ino)?;
        for &(_, fb) in self.user.range((ino, 0)..=(ino, u64::MAX)) {
            match fk.lookup(fb) {
                Some(e) if !e.unw => {}
                _ => return Err(LogError::Corrupt("INTENT: fsync'd block is not a written extent")),
            }
            if sz < (fb + 1) * self.bs as u64 {
                return Err(LogError::Corrupt("INTENT: fsync'd block beyond di_size"));
            }
        }
        Ok(())
    }

    fn drop_pages(&mut self, ino: u64, from: u64, to: u64) {
        let ks: Vec<(u64, u64)> = self.pages.range((ino, from)..(ino, to)).map(|(k, _)| *k).collect();
        for k in ks {
            self.pages.remove(&k);
            self.dirty.remove(&k);
        }
        let ks: Vec<(u64, u64)> = self.user.range((ino, from)..(ino, to)).copied().collect();
        for k in ks {
            self.user.remove(&k);
        }
    }

    /// ftruncate to `blocks` blocks.
    pub fn truncate<D: LogDev>(&mut self, xl: &mut XLog<D>, ino: u64, blocks: u64) -> Result<()> {
        self.drop_pages(ino, blocks, u64::MAX);
        self.size.insert(ino, blocks);
        let want = blocks * self.bs as u64;
        // size first (one transaction), then the blocks past it
        let mut tp = xl.trans_alloc(RES)?;
        let ip = xl.inode_mut(&mut tp, ino)?;
        let fl = be16(ip, 90);
        let nfl = if blocks == 0 { fl & !DIFLAG_PREALLOC } else { fl };
        if be64(ip, 56) != want || nfl != fl {
            ip[56..64].copy_from_slice(&want.to_be_bytes());
            ip[90..92].copy_from_slice(&nfl.to_be_bytes());
            xl.log_inode(&mut tp, ino)?;
            xl.trans_commit(tp)?;
            self.record(xl)?;
        } else {
            xl.trans_cancel(tp)?;
        }
        self.unmap(xl, ino, blocks, u64::MAX / 2)
    }

    fn unmap<D: LogDev>(&mut self, xl: &mut XLog<D>, ino: u64, off: u64, len: u64) -> Result<()> {
        if crate::reflink::is_reflink(xl, ino)? {
            crate::reflink::release(xl, ino, off, len)?;
            return self.record(xl);
        }
        // the intents of the chain carry one EFI and one RUI record per extent taken out
        let (f0, _) = load_ro(xl, ino)?;
        let gone = f0.exts.iter().filter(|e| e.end() > off && e.off < off.saturating_add(len)).count() as u32;
        let res = res_for(xl, ino, 4)?.saturating_add(gone.saturating_mul(96));
        let mut tp = xl.trans_alloc_blocks(res, crate::resv::data_unmap(xl, ino, gone as u64)?, Resv::Free)?;
        let mut d = Dfops::new();
        // every work transaction logs the intents of what is left again
        d.roll_bytes = RES.saturating_add(gone.saturating_mul(96));
        d.force_after_intents = self.force_intents;
        let mut fk = load(xl, &mut tp, ino)?;
        if fk.exts.iter().all(|e| e.end() <= off || e.off >= off.saturating_add(len)) {
            return xl.trans_cancel(tp);
        }
        let mut a = Alloc::new(xl, &mut tp);
        lock_fork_ags(&mut a, ino, &fk, &[(off, len)])?;
        let delta = unmap_range(&mut a, &mut d, ino, &mut fk, off, len)?;
        store(&mut a, &mut d, ino, &mut fk, delta)?;
        a.finish(&mut d)?;
        drop(a);
        xl.trans_commit(tp)?;
        self.record(xl)
    }

    /// fallocate(PUNCH_HOLE | KEEP_SIZE).
    pub fn punch<D: LogDev>(&mut self, xl: &mut XLog<D>, ino: u64, off: u64, len: u64) -> Result<()> {
        self.drop_pages(ino, off, off + len);
        self.unmap(xl, ino, off, len)
    }

    /// fallocate(0 or KEEP_SIZE): unwritten blocks over the holes; the size follows unless `keep`.
    pub fn fallocate<D: LogDev>(&mut self, xl: &mut XLog<D>, ino: u64, off: u64, len: u64, keep: bool) -> Result<()> {
        let res = res_for(xl, ino, 4)?;
        let (f0, _) = load_ro(xl, ino)?;
        let holes: u64 = f0.holes(off, len).iter().map(|&(_, n)| n as u64).sum();
        let blocks = if holes == 0 { 0 } else { crate::resv::data_map(xl, ino, holes)? };
        let mut tp = xl.trans_alloc_blocks(res, blocks, Resv::Normal)?;
        let mut d = Dfops::new();
        d.force_after_intents = self.force_intents;
        let mut fk = load(xl, &mut tp, ino)?;
        let mut a = Alloc::new(xl, &mut tp);
        lock_fork_ags(&mut a, ino, &fk, &[])?;
        let (added, short) = alloc_range_p(&mut a, &mut d, ino, &mut fk, off, len, true)?;
        let keep = keep || short;
        let mut size_up = false;
        if !keep && (off + len) * self.bs as u64 > self.size[&ino] * self.bs as u64 {
            self.size.insert(ino, off + len);
        }
        let want = self.size[&ino] * self.bs as u64;
        let ip = a.xl.inode_mut(a.tp, ino)?;
        if !keep && be64(ip, 56) < want {
            ip[56..64].copy_from_slice(&want.to_be_bytes());
            size_up = true;
        }
        // like Linux, fallocate marks the inode: its blocks beyond EOF are not trimmed at inactivation
        if be16(ip, 90) & DIFLAG_PREALLOC == 0 {
            let fl = be16(ip, 90) | DIFLAG_PREALLOC;
            ip[90..92].copy_from_slice(&fl.to_be_bytes());
            size_up = true;
        }
        if added == 0 && !size_up {
            drop(a);
            xl.trans_cancel(tp)?;
            return if short { Err(LogError::NoSpace) } else { Ok(()) };
        }
        if added != 0 {
            store(&mut a, &mut d, ino, &mut fk, added)?;
            a.finish(&mut d)?;
        } else {
            a.xl.log_inode(a.tp, ino)?;
        }
        drop(a);
        xl.trans_commit(tp)?;
        self.record(xl)?;
        if short { Err(LogError::NoSpace) } else { Ok(()) }
    }
}

impl Files {
    /// Every block holding user data that is not dirty reads back from the device (through the
    /// fork) as the page cache has it.
    pub fn verify<D: LogDev>(&self, xl: &XLog<D>) -> Result<()> {
        for &(ino, fb) in &self.user {
            if self.dirty.contains(&(ino, fb)) {
                continue;
            }
            let (fk, _) = load_ro(xl, ino)?;
            let e = fk.lookup(fb).ok_or(LogError::Corrupt("verify: user block unmapped"))?;
            if e.unw {
                return Err(LogError::Corrupt("verify: user block unwritten"));
            }
            let mut b = vec![0u8; self.bs];
            xl.dev.read(xl.sb.fsb_daddr(e.fsb + (fb - e.off)), &mut b)?;
            if b != self.pages[&(ino, fb)].1 {
                return Err(LogError::Corrupt("verify: block content differs from the page"));
            }
        }
        Ok(())
    }
}

fn ext_at(sb: &xfs_core::sb::Superblock, fsb: u64, len: u32) -> Extent {
    Extent { agno: sb.fsb_agno(fsb), agbno: sb.fsb_agbno(fsb), len }
}

impl Files {
    /// Move the block at `soff` of `src` to the hole at `doff` of `dst`: a BUI unmap of the source
    /// and a BUI map of the destination, no allocation or free. Returns false when the source is a
    /// hole or the destination is mapped.
    pub fn move_bui<D: LogDev>(&mut self, xl: &mut XLog<D>, src: u64, soff: u64, dst: u64, doff: u64) -> Result<bool> {
        self.writeback(xl, src)?;
        self.writeback(xl, dst)?;
        let res = fork_res(xl, src, res_for(xl, dst, 4)?, 4)?;
        let blocks = crate::resv::data_convert(xl, dst, 1)? + crate::resv::data_unmap(xl, src, 1)?;
        let mut tp = xl.trans_alloc_blocks(res, blocks, Resv::Pool)?;
        let mut d = Dfops::new();
        d.force_after_intents = self.force_intents;
        let fs_ = load(xl, &mut tp, src)?;
        let fd_ = load(xl, &mut tp, dst)?;
        let sb = xl.sb.clone();
        let (Some(se), None) = (fs_.lookup(soff), fd_.lookup(doff)) else {
            xl.trans_cancel(tp)?;
            return Ok(false);
        };
        let fsb = se.fsb + (soff - se.off);
        let p = ext_at(&sb, fsb, 1);
        d.bui(BuiWork { map: false, ino: src, off: soff, e: p, unw: se.unw })?;
        d.bui(BuiWork { map: true, ino: dst, off: doff, e: p, unw: se.unw })?;
        if !se.unw {
            // the block carries the source's pattern to its new place
            if let Some(w) = self.writes.iter().rev().find(|w| w.ino == src && w.fb == soff && w.fsb == fsb).copied() {
                self.writes.push(WRec { ino: dst, fb: doff, fsb, gen: w.gen, w: self.snaps.len(), pino: w.pino, pfb: w.pfb });
            }
        }
        self.drop_pages(src, soff, soff + 1);
        // the destination grows to cover the block, in the transaction that logs the intents
        let want = (doff + 1) * self.bs as u64;
        let ip = xl.inode_mut(&mut tp, dst)?;
        if be64(ip, 56) < want {
            ip[56..64].copy_from_slice(&want.to_be_bytes());
            xl.log_inode(&mut tp, dst)?;
            let c = self.size.entry(dst).or_insert(0);
            *c = (*c).max(doff + 1);
        }
        Alloc::new(xl, &mut tp).finish(&mut d)?;
        xl.trans_commit(tp)?;
        self.record(xl)?;
        Ok(true)
    }
}
