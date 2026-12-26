//! Deferred operations (lane xfsalloc): work that a transaction promises to finish in later,
//! rolled transactions, protected by intent items in the log.
//!
//! A free of an extent is two operations: the free-space change (intent EFI, done item EFD) and
//! the reverse-mapping change (intent RUI, done item RUD). `Alloc::finish` logs the intents in the
//! caller's transaction, commits it (the roll), then performs the work in a fresh transaction
//! that also logs the done items: one checkpoint holds the work and its done item together, so
//! recovery finishes exactly the operations whose done item is missing, whichever checkpoint the
//! crash fell between. The intents of the whole batch sit before every done item in the
//! checkpoint (recovery meets an intent first), and an intent keeps the log tail back until its
//! done item is logged.
//!
//! Order inside the work transaction: reverse-mapping changes first, then the free-space changes. A
//! freed extent is free the moment it is in the bnobt, and a later AGFL refill in the same
//! transaction may take it for the AG; its file mapping must be gone by then.
//!
//! Item layouts (host order, derived from `xfs_logprint` dumps and the book's journaling chapter,
//! checked by Linux replaying them): EFI/EFD { type u16, size u16 = 1, nextents u32, id u64,
//! extents { start fsb u64, len u32, pad u32 } }; RUI { type, size, nextents, id, extents { owner
//! u64, start fsb u64, file offset u64, len u32, flags u32 } }; RUD { type, size, pad u32, rui id
//! u64 }; CUI/CUD the same with extents { start fsb u64, len u32, type u32 }.
//!
//! Reference counts: this writer changes a count in the transaction that changes the mapping and never logs a CUI of
//! its own. It finishes those that Linux left (`refc_work`).
use crate::items::*;
use crate::space::*;
use crate::write::*;
use crate::*;
use alloc::vec::Vec;
use xfs_core::allocfmt::*;

/// rui extent types and flag bits. derived: low byte of me_flags in logs of Linux rmap changes.
pub const RUI_MAP: u32 = 1;
/// `RUI_MAP` and `RUI_UNMAP` of a file whose blocks other files may map too.
pub const RUI_MAP_SHARED: u32 = 2;
pub const RUI_UNMAP: u32 = 3;
pub const RUI_UNMAP_SHARED: u32 = 4;
pub const RUI_ALLOC: u32 = 7;
pub const RUI_FREE: u32 = 8;
/// What a CUI does to the count of its blocks: one more, one less; a staging extent (record with `REFC_COW`) comes, goes.
pub const CUI_INC: u32 = 1;
pub const CUI_DEC: u32 = 2;
pub const CUI_COW_ALLOC: u32 = 3;
pub const CUI_COW_FREE: u32 = 4;
/// Runs of blocks with one count that a transaction of recovery changes.
const REFC_BATCH: usize = 8;
/// Most extents one EFI carries.
pub const EFI_MAX: usize = 16;
pub const RUI_ATTR_FORK: u32 = 1 << 31;
pub const RUI_BMBT: u32 = 1 << 30;
pub const RUI_UNWRITTEN: u32 = 1 << 29;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RmapOp {
    Map,
    Unmap,
}

#[derive(Debug, Clone)]
struct RmapWork {
    op: RmapOp,
    e: Extent,
    owner: u64,
    off: u64,
    /// Logged as a change of shared blocks (recovery): records of other files may overlap, whatever the inode says now.
    shared: bool,
}

#[derive(Debug, Clone, Copy)]
struct RefcWork {
    ty: u32,
    e: Extent,
}

/// A block-mapping change of an inode's data fork (BUI): map or unmap one extent, the blocks
/// themselves are owned and freed by someone else (the free is a separate EFI, a remap moves them to
/// another file). Finished in the work transactions; the reverse-mapping change it implies is
/// queued by the work (RUI), as Linux's recovery does when it finishes a BUI.
#[derive(Debug, Clone, Copy)]
pub struct BuiWork {
    pub map: bool,
    pub ino: u64,
    pub off: u64,
    pub e: Extent,
    pub unw: bool,
}

/// Test hook: skip the BUD (the crash matrix must catch it: recovery would repeat a finished change).
pub static BROKEN_NO_BUD: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);

pub const LI_BUI_MAP: u32 = 1;
pub const LI_BUI_UNMAP: u32 = 2;
pub const BUI_UNWRITTEN: u32 = 1 << 30;

/// The queue of deferred operations of one transaction chain.
#[derive(Debug, Clone)]
pub struct Dfops {
    frees: Vec<Extent>,
    rmaps: Vec<RmapWork>,
    buis: Vec<BuiWork>,
    /// Force the log after the intents' transaction commits (tests: a crash can then fall between
    /// the intents and the work).
    pub force_after_intents: bool,
    /// Log reservation (payload bytes) of the rolled transactions.
    pub roll_bytes: u32,
    /// Extents one work transaction finishes (the rest is carried by new intents).
    pub batch: usize,
    /// Free blocks the chain's transactions are promised (taken from the transaction that queued
    /// the work by `finish`).
    pub(crate) carry: (u64, Resv),
}

impl Default for Dfops {
    fn default() -> Self {
        Dfops { frees: Vec::new(), rmaps: Vec::new(), buis: Vec::new(), force_after_intents: false, roll_bytes: 65536, batch: 6, carry: (0, Resv::Normal) }
    }
}

impl Dfops {
    pub fn new() -> Dfops {
        Dfops::default()
    }
    pub fn free(&mut self, e: Extent) -> Result<()> {
        try_push(&mut self.frees, e)
    }
    pub fn rmap(&mut self, op: RmapOp, e: Extent, owner: u64, off: u64) -> Result<()> {
        try_push(&mut self.rmaps, RmapWork { op, e, owner, off, shared: false })
    }
    pub fn bui(&mut self, b: BuiWork) -> Result<()> {
        try_push(&mut self.buis, b)
    }
    pub fn is_empty(&self) -> bool {
        self.frees.is_empty() && self.rmaps.is_empty() && self.buis.is_empty()
    }
}

/// Header of an intent or done item with room for `body` bytes after it.
fn hdr(ty: u16, n: u32, id: u64, body: usize) -> Result<Vec<u8>> {
    let mut v = try_with_cap(16 + body)?;
    v.extend_from_slice(&ty.to_le_bytes());
    v.extend_from_slice(&1u16.to_le_bytes());
    v.extend_from_slice(&n.to_le_bytes());
    v.extend_from_slice(&id.to_le_bytes());
    Ok(v)
}

/// The done item of intent `id`.
pub(crate) fn done_item(ty: u16, id: u64) -> Result<Vec<Vec<u8>>> {
    try_one(hdr(ty, 0, id, 0)?)
}

/// An operation that the log has begun and not finished (`recover.rs`).
pub(crate) struct Intent {
    /// The item as it is in the log.
    pub regions: Vec<Vec<u8>>,
    work: Work,
}
enum Work {
    Free(Vec<Extent>),
    Rmap(Vec<RmapWork>),
    Bmap(BuiWork),
    Parent(crate::attr::ParentWork),
    Refc(Vec<RefcWork>),
}

/// Blocks without a mapping, logged for freeing (`id`): recovery does it after everything else.
pub(crate) struct LateFree {
    id: u64,
    list: Vec<Extent>,
}

impl LateFree {
    pub(crate) fn finish<D: LogDev>(self, xl: &mut XLog<D>) -> Result<()> {
        let mut d = Dfops::new();
        d.carry = (crate::resv::convert_step_min(xl)?, Resv::Free);
        let mut tp = Txn::null();
        let frees = try_clone(&self.list)?;
        Alloc::new(xl, &mut tp).work(&d, Vec::new(), Vec::new(), frees, None, try_one((self.id, self.list))?)?;
        xl.trans_commit(tp)
    }
}

impl Intent {
    /// The unfinished item `p`. What this writer cannot finish is refused, as is anything outside the volume. `reflink`: changes of
    /// shared blocks are taken.
    pub(crate) fn parse(sb: &xfs_core::sb::Superblock, p: &Pending, reflink: bool) -> Result<Intent> {
        const BAD: LogError = LogError::Corrupt("intent");
        if p.ty == LI_ATTRI {
            let work = Work::Parent(crate::attr::ParentWork::parse(sb, &p.regions)?);
            let mut regions = try_with_cap(p.regions.len())?;
            for r in &p.regions {
                regions.push(try_bytes(r)?);
            }
            return Ok(Intent { regions, work });
        }
        let [r] = p.regions.as_slice() else { return Err(LogError::Unsupported("intent with several regions")) };
        let n = rd32(r, 4) as usize;
        let size = match p.ty {
            LI_EFI => 16,
            LI_RUI | LI_BUI => 32,
            LI_CUI if reflink => 16,
            _ => return Err(LogError::Unsupported("unfinished refcount or exchange operation")),
        };
        if n == 0 || n.checked_mul(size).and_then(|b| b.checked_add(16)) != Some(r.len()) {
            return Err(BAD);
        }
        let ext = |fsb: u64, len: u32| -> Result<Extent> {
            let (ag, bno) = (fsb >> sb.agblklog, fsb & ((1u64 << sb.agblklog) - 1));
            // superblock, AGF, AGI and AGFL are nobody's to free or map
            let hdr = (4 * 512u64).div_ceil(sb.blocksize as u64);
            if len == 0 || ag >= sb.agcount as u64 || bno < hdr || bno + len as u64 > sb.ag_blocks(ag as u32) as u64 {
                return Err(BAD);
            }
            Ok(Extent { agno: ag as u32, agbno: bno as u32, len })
        };
        let recs = r[16..].chunks_exact(size);
        let work = match p.ty {
            LI_EFI => {
                let mut v = try_with_cap(n)?;
                for x in recs {
                    v.push(ext(rd64(x, 0), rd32(x, 8))?);
                }
                Work::Free(v)
            }
            LI_CUI => {
                let mut v = try_with_cap(n)?;
                for x in recs {
                    let ty = rd32(x, 12);
                    if !(CUI_INC..=CUI_COW_FREE).contains(&ty) {
                        return Err(BAD);
                    }
                    v.push(RefcWork { ty, e: ext(rd64(x, 0), rd32(x, 8))? });
                }
                Work::Refc(v)
            }
            LI_RUI => {
                let mut v = try_with_cap(n)?;
                for x in recs {
                    let (owner, off, fl) = (rd64(x, 0), rd64(x, 16), rd32(x, 28));
                    let (op, shared) = match fl & 0xff {
                        RUI_MAP | RUI_ALLOC => (RmapOp::Map, false),
                        RUI_UNMAP | RUI_FREE => (RmapOp::Unmap, false),
                        RUI_MAP_SHARED if reflink => (RmapOp::Map, true),
                        RUI_UNMAP_SHARED if reflink => (RmapOp::Unmap, true),
                        _ => return Err(LogError::Unsupported("unfinished reverse-mapping conversion")),
                    };
                    if off & !RMAP_OFF_MASK != 0 || (shared && (special_owner(owner) || fl & (RUI_ATTR_FORK | RUI_BMBT) != 0)) {
                        return Err(BAD);
                    }
                    let mut o = off;
                    for (bit, to) in [(RUI_UNWRITTEN, RMAP_UNWRITTEN), (RUI_ATTR_FORK, RMAP_ATTR_FORK), (RUI_BMBT, RMAP_BMBT_BLOCK)] {
                        if fl & bit != 0 {
                            o |= to;
                        }
                    }
                    v.push(RmapWork { op, e: ext(rd64(x, 8), rd32(x, 24))?, owner, off: o, shared });
                }
                Work::Rmap(v)
            }
            _ => {
                let fl = rd32(r, 16 + 28);
                if n != 1 || fl & RUI_ATTR_FORK != 0 {
                    return Err(LogError::Unsupported("unfinished mapping change of an attribute fork"));
                }
                let map = match fl & 0xff {
                    LI_BUI_MAP => true,
                    LI_BUI_UNMAP => false,
                    _ => return Err(BAD),
                };
                Work::Bmap(BuiWork { map, ino: rd64(r, 16), off: rd64(r, 32), e: ext(rd64(r, 24), rd32(r, 40))?, unw: fl & BUI_UNWRITTEN != 0 })
            }
        };
        Ok(Intent { regions: try_one(try_bytes(r)?)?, work })
    }
    pub(crate) fn bytes(&self) -> usize {
        self.regions.iter().map(|r| r.len()).sum()
    }
    /// The order of recovery: mappings, reverse mappings, reference counts, and the free space last (see the module comment).
    pub(crate) fn rank(&self) -> u8 {
        match self.work {
            Work::Bmap(_) | Work::Parent(_) => 0,
            Work::Rmap(_) => 1,
            Work::Refc(_) => 2,
            Work::Free(_) => 3,
        }
    }
    /// Do what the intent, logged again as `id`, says. What is left over of it is logged as intents of its own; blocks to free when
    /// all intents are done go to `late`.
    pub(crate) fn finish<D: LogDev>(self, xl: &mut XLog<D>, id: u64, late: &mut Vec<LateFree>) -> Result<()> {
        if let Work::Parent(w) = &self.work {
            return w.finish(xl, id);
        }
        let mut d = Dfops::new();
        d.roll_bytes = match &self.work {
            Work::Bmap(b) => crate::bmap::fork_res(xl, b.ino, 65536, 4)?,
            _ => 65536u32.saturating_add(self.bytes() as u32 * 2),
        };
        d.carry = (crate::resv::convert_step_min(xl)?, Resv::Free);
        let mut tp = Txn::null();
        let mut a = Alloc::new(xl, &mut tp);
        match self.work {
            Work::Free(v) => {
                let mut one = try_with_cap(1)?;
                one.push((id, try_clone(&v)?));
                a.work(&d, Vec::new(), Vec::new(), v, None, one)?;
            }
            Work::Rmap(v) => a.work(&d, Vec::new(), v, Vec::new(), Some(id), Vec::new())?,
            Work::Bmap(b) => a.work(&d, try_one((id, b))?, Vec::new(), Vec::new(), None, Vec::new())?,
            Work::Refc(v) => a.refc_work(&d, id, v, late)?,
            Work::Parent(_) => {}
        }
        drop(a);
        xl.trans_commit(tp)
    }
}

fn try_clone(v: &[Extent]) -> Result<Vec<Extent>> {
    let mut o = try_with_cap(v.len())?;
    o.extend_from_slice(v);
    Ok(o)
}

impl<'a, D: LogDev> Alloc<'a, D> {
    fn fsb(&self, e: &Extent) -> u64 {
        ((e.agno as u64) << self.xl.sb.agblklog) | e.agbno as u64
    }

    fn ext_region(&self, ty: u16, id: u64, frees: &[Extent]) -> Result<Vec<u8>> {
        let mut v = hdr(ty, frees.len() as u32, id, frees.len() * 16)?;
        for e in frees {
            v.extend_from_slice(&self.fsb(e).to_le_bytes());
            v.extend_from_slice(&e.len.to_le_bytes());
            v.extend_from_slice(&0u32.to_le_bytes());
        }
        Ok(v)
    }

    fn rui_region(&self, ty: u16, id: u64, w: &[RmapWork]) -> Result<Vec<u8>> {
        let mut v = hdr(ty, w.len() as u32, id, w.len() * 32)?;
        for r in w {
            let special = special_owner(r.owner);
            let shared = r.shared || self.may_share(r.owner, r.off);
            let mut ty = match (r.op, special) {
                (RmapOp::Map, false) if shared => RUI_MAP_SHARED,
                (RmapOp::Unmap, false) if shared => RUI_UNMAP_SHARED,
                (RmapOp::Map, false) => RUI_MAP,
                (RmapOp::Unmap, false) => RUI_UNMAP,
                (RmapOp::Map, true) => RUI_ALLOC,
                (RmapOp::Unmap, true) => RUI_FREE,
            };
            if r.off & RMAP_UNWRITTEN != 0 {
                ty |= RUI_UNWRITTEN;
            }
            if r.off & RMAP_ATTR_FORK != 0 {
                ty |= RUI_ATTR_FORK;
            }
            if r.off & RMAP_BMBT_BLOCK != 0 {
                ty |= RUI_BMBT;
            }
            v.extend_from_slice(&r.owner.to_le_bytes());
            v.extend_from_slice(&self.fsb(&r.e).to_le_bytes());
            v.extend_from_slice(&(r.off & RMAP_OFF_MASK).to_le_bytes());
            v.extend_from_slice(&(r.e.len as u64).to_le_bytes()[..4]);
            v.extend_from_slice(&ty.to_le_bytes());
        }
        Ok(v)
    }

    /// Commit the running transaction and start a new one: its changes sit in the CIL, nothing
    /// is held any more.
    pub fn roll(&mut self, force: bool, bytes: u32) -> Result<()> {
        let old = core::mem::replace(self.tp, Txn::null());
        let (blocks, kind) = XLog::<D>::txn_blocks(&old);
        self.xl.trans_commit(old)?;
        if force {
            self.xl.log_force()?;
        }
        *self.tp = self.xl.trans_alloc_carry(bytes, blocks, kind)?;
        Ok(())
    }

    fn log_bui(&mut self, b: &BuiWork) -> Result<u64> {
        let id = self.xl.new_intent_id();
        let mut v = hdr(LI_BUI, 1, id, 32)?;
        v.extend_from_slice(&b.ino.to_le_bytes());
        v.extend_from_slice(&self.fsb(&b.e).to_le_bytes());
        v.extend_from_slice(&b.off.to_le_bytes());
        v.extend_from_slice(&b.e.len.to_le_bytes());
        let ty = if b.map { LI_BUI_MAP } else { LI_BUI_UNMAP } | if b.unw { BUI_UNWRITTEN } else { 0 };
        v.extend_from_slice(&ty.to_le_bytes());
        self.xl.log_raw(self.tp, Key::Intent(id), try_one(v)?)?;
        Ok(id)
    }

    fn log_bud(&mut self, id: u64) -> Result<()> {
        if BROKEN_NO_BUD.load(core::sync::atomic::Ordering::Relaxed) {
            // broken on purpose: the done item of a mapping change is never logged
            return Ok(());
        }
        let v = hdr(LI_BUD, 0, id, 0)?;
        self.xl.log_raw(self.tp, Key::Done(id), try_one(v)?)
    }

    /// Perform one BUI: edit the fork, queue the rmap change.
    fn bui_one(&mut self, b: &BuiWork, rmaps: &mut Vec<RmapWork>, extra: &mut Vec<Extent>) -> Result<()> {
        let mut fk = crate::bmap::load(self.xl, self.tp, b.ino)?;
        let flags = if b.unw { RMAP_UNWRITTEN } else { 0 };
        let delta;
        if b.map {
            fk.insert(crate::bmap::Ext { off: b.off, fsb: self.fsb(&b.e), len: b.e.len, unw: b.unw })?;
            try_push(rmaps, RmapWork { op: RmapOp::Map, e: b.e, owner: b.ino, off: rmap_pack(b.off, flags), shared: false })?;
            delta = b.e.len as i64;
        } else {
            let gone = fk.cut(b.off, b.e.len as u64)?;
            if gone.len() != 1 || gone[0].fsb != self.fsb(&b.e) || gone[0].len != b.e.len || gone[0].unw != b.unw {
                return Err(LogError::Corrupt("bui: unmap does not match a mapping"));
            }
            try_push(rmaps, RmapWork { op: RmapOp::Unmap, e: b.e, owner: b.ino, off: rmap_pack(b.off, flags), shared: false })?;
            delta = -(b.e.len as i64);
        }
        let mut sub = Dfops::new();
        crate::bmap::store(self, &mut sub, b.ino, &mut fk, delta)?;
        if !sub.rmaps.is_empty() || !sub.buis.is_empty() {
            return Err(LogError::Unsupported("bui: unexpected queued work of a fork store"));
        }
        // blocks of a tree that shrank: freed by an EFI logged in the same transaction
        try_append(extra, sub.frees)?;
        Ok(())
    }

    fn log_rui(&mut self, rmaps: &[RmapWork]) -> Result<u64> {
        let id = self.xl.new_intent_id();
        let r = self.rui_region(LI_RUI, id, rmaps)?;
        self.xl.log_raw(self.tp, Key::Intent(id), try_one(r)?)?;
        Ok(id)
    }

    fn log_efi(&mut self, frees: &[Extent]) -> Result<u64> {
        let id = self.xl.new_intent_id();
        let r = self.ext_region(LI_EFI, id, frees)?;
        self.xl.log_raw(self.tp, Key::Intent(id), try_one(r)?)?;
        Ok(id)
    }

    /// The frees as EFIs of at most `EFI_MAX` extents each (Linux recovers an EFI in one
    /// transaction of the size of a truncate, so an intent must stay small).
    fn log_efis(&mut self, frees: &[Extent]) -> Result<Vec<(u64, Vec<Extent>)>> {
        let mut out = try_with_cap(frees.len().div_ceil(EFI_MAX))?;
        for c in frees.chunks(EFI_MAX) {
            let mut l = try_with_cap(c.len())?;
            l.extend_from_slice(c);
            out.push((self.log_efi(c)?, l));
        }
        Ok(out)
    }

    /// The done items of the EFIs, each naming the extents of the intent it closes.
    fn done_efis(&mut self, efis: Vec<(u64, Vec<Extent>)>) -> Result<()> {
        for (id, list) in efis {
            let v = self.ext_region(LI_EFD, id, &list)?;
            self.xl.log_raw(self.tp, Key::Done(id), try_one(v)?)?;
        }
        Ok(())
    }

    /// A short AGFL is tolerated here: work that frees space must not fail because the AG is out
    /// of it; the freed blocks refill the AGFL afterwards.
    pub(crate) fn agfl_fix_soft(&mut self, agno: u32) -> Result<()> {
        match self.agfl_fix(agno) {
            Err(LogError::NoSpace) => Ok(()),
            r => r,
        }
    }

    /// Run every queued operation to completion. The intents are logged in the running
    /// transaction, which is committed (the roll); the work then runs in fresh transactions, at
    /// most `batch` extents each, rmap changes before frees. Each work transaction logs the done
    /// items of the intents it finishes or replaces, and a new intent for what remains (the
    /// relog: only the newest intents pin the log tail, and recovery of any crash point finishes
    /// all of the rest). The running transaction at return is the last work transaction, still
    /// open for the caller's remaining changes.
    ///
    /// Once the intents are committed an error cannot be undone: the filesystem is shut down, so
    /// that no clean unmount record hides them from recovery.
    pub fn finish(&mut self, d: &mut Dfops) -> Result<()> {
        if d.is_empty() {
            return Ok(());
        }
        let mut frees = core::mem::take(&mut d.frees);
        frees.sort_unstable_by_key(|e| (e.agno, e.agbno));
        let mut rmaps = core::mem::take(&mut d.rmaps);
        rmaps.sort_by_key(|r| (r.e.agno, r.e.agbno));
        // the RUI first: recovery finishes the unfinished intents in log order, and the
        // reverse-mapping change must precede the free-space change (see the module comment)
        let buis = core::mem::take(&mut d.buis);
        // the mapping changes come first: their reverse mappings are queued by their work
        let mut bui_ids: Vec<(u64, BuiWork)> = try_with_cap(buis.len())?;
        for b in &buis {
            bui_ids.push((self.log_bui(b)?, *b));
        }
        let rui = if rmaps.is_empty() { None } else { Some(self.log_rui(&rmaps)?) };
        let efi = self.log_efis(&frees)?;
        let old = core::mem::replace(self.tp, Txn::null());
        d.carry = XLog::<D>::txn_blocks(&old);
        self.xl.trans_commit(old)?;
        let r = self.work(d, bui_ids, rmaps, frees, rui, efi);
        match r {
            Err(LogError::Shutdown(w)) => Err(LogError::Shutdown(w)),
            Err(e) => {
                #[cfg(feature = "dbg")]
                std::eprintln!("deferred work failed: {:?}", e);
                let _ = e;
                Err(self.xl.shutdown("deferred work failed after its intents were committed"))
            }
            Ok(()) => Ok(()),
        }
    }

    /// Finish the changes of reference counts `v` of the CUI `id`: at most `REFC_BATCH` runs of blocks in a transaction,
    /// which also logs the done item, a new CUI for the rest, and an EFI for blocks that have no mapping left (`late`).
    fn refc_work(&mut self, d: &Dfops, mut id: u64, v: Vec<RefcWork>, late: &mut Vec<LateFree>) -> Result<()> {
        let mut todo = v.into_iter();
        let mut cur = todo.next();
        while cur.is_some() {
            let ag = cur.map_or(0, |w| w.e.agno);
            let blocks = d.carry.0 + REFC_BATCH as u64 * crate::reflink::refc_blocks(self.xl, ag)?;
            *self.tp = self.xl.trans_alloc_carry(d.roll_bytes, blocks, d.carry.1)?;
            let mut frees = Vec::new();
            for _ in 0..REFC_BATCH {
                // (one AG in a transaction: the extents of a CUI need not be in the order of the AGs)
                let Some(w) = cur.filter(|w| w.e.agno == ag) else { break };
                let e = w.e;
                self.xl.lock_ag(self.tp, e.agno)?;
                self.agfl_fix_soft(e.agno)?;
                let n = match w.ty {
                    CUI_COW_ALLOC | CUI_COW_FREE => {
                        self.refc_staging(e, w.ty == CUI_COW_ALLOC)?;
                        e.len
                    }
                    _ => {
                        let (refs, n) = crate::reflink::refc_at(self.xl, e.agno, e.agbno)?;
                        let n = n.min(e.len);
                        if w.ty == CUI_INC {
                            self.refc_set(e.agno, e.agbno, n, refs, refs.checked_add(1).ok_or(LogError::Corrupt("refcount"))?)?;
                        } else if refs > 1 {
                            self.refc_set(e.agno, e.agbno, n, refs, refs - 1)?;
                        } else {
                            try_push(&mut frees, Extent { len: n, ..e })?;
                        }
                        n
                    }
                };
                cur = if n < e.len { Some(RefcWork { e: Extent { agno: e.agno, agbno: e.agbno + n, len: e.len - n }, ..w }) } else { todo.next() };
            }
            let old = id;
            if let Some(w) = &cur {
                id = self.log_cui(w, todo.as_slice())?;
            }
            if !frees.is_empty() {
                let e = self.log_efi(&frees)?;
                try_push(late, LateFree { id: e, list: frees })?;
            }
            let v = hdr(LI_CUD, 0, old, 0)?;
            self.xl.log_raw(self.tp, Key::Done(old), try_one(v)?)?;
            if cur.is_some() {
                let tp = core::mem::replace(self.tp, Txn::null());
                self.xl.trans_commit(tp)?;
            }
        }
        Ok(())
    }

    fn log_cui(&mut self, first: &RefcWork, rest: &[RefcWork]) -> Result<u64> {
        let id = self.xl.new_intent_id();
        let n = 1 + rest.len();
        let mut v = hdr(LI_CUI, n as u32, id, n * 16)?;
        for w in core::iter::once(first).chain(rest) {
            v.extend_from_slice(&self.fsb(&w.e).to_le_bytes());
            v.extend_from_slice(&w.e.len.to_le_bytes());
            v.extend_from_slice(&w.ty.to_le_bytes());
        }
        self.xl.log_raw(self.tp, Key::Intent(id), try_one(v)?)?;
        Ok(id)
    }

    fn work(&mut self, d: &Dfops, buis: Vec<(u64, BuiWork)>, mut rmaps: Vec<RmapWork>, mut frees: Vec<Extent>, mut rui: Option<u64>, mut efi: Vec<(u64, Vec<Extent>)>) -> Result<()> {
        if d.force_after_intents {
            self.xl.log_force()?;
        }
        let n = d.batch.max(1);
        *self.tp = self.xl.trans_alloc_carry(d.roll_bytes, d.carry.0, d.carry.1)?;
        if !buis.is_empty() {
            if rui.is_some() {
                return Err(LogError::Unsupported("bui: not combined with queued rmap changes"));
            }
            // one transaction performs the mapping changes and logs their done items together with
            // the intents of the reverse-mapping changes they imply
            let mut nr: Vec<RmapWork> = Vec::new();
            let mut extra: Vec<Extent> = Vec::new();
            for (_, b) in &buis {
                self.bui_one(b, &mut nr, &mut extra)?;
            }
            nr.sort_by_key(|r| (r.e.agno, r.e.agbno));
            // the reverse-mapping change is logged before any free: recovery finishes intents in log order
            if !nr.is_empty() {
                rui = Some(self.log_rui(&nr)?);
            }
            if !extra.is_empty() {
                // EFIs that cover every free of the chain replace the first ones
                let old = core::mem::take(&mut efi);
                self.done_efis(old)?;
                try_append(&mut frees, extra)?;
                frees.sort_unstable_by_key(|e| (e.agno, e.agbno));
                efi = self.log_efis(&frees)?;
            }
            for (id, _) in &buis {
                self.log_bud(*id)?;
            }
            rmaps = nr;
            if rmaps.is_empty() && frees.is_empty() {
                return Ok(());
            }
            self.roll(false, d.roll_bytes)?;
        }
        loop {
            if !rmaps.is_empty() {
                let k = n.min(rmaps.len());
                for r in rmaps.drain(..k) {
                    self.xl.lock_ag(self.tp, r.e.agno)?;
                    self.agfl_fix_soft(r.e.agno)?;
                    match r.op {
                        RmapOp::Map if r.shared => self.rmap_map_shared(r.e.agno, r.e.agbno, r.e.len, r.owner, r.off)?,
                        RmapOp::Unmap if r.shared => self.rmap_unmap_shared(r.e.agno, r.e.agbno, r.e.len, r.owner, r.off)?,
                        RmapOp::Map => self.rmap_map(r.e.agno, r.e.agbno, r.e.len, r.owner, r.off)?,
                        RmapOp::Unmap => self.rmap_unmap(r.e.agno, r.e.agbno, r.e.len, r.owner, r.off)?,
                    }
                }
            } else {
                let k = n.min(frees.len());
                for e in frees.drain(..k) {
                    self.xl.lock_ag(self.tp, e.agno)?;
                    self.agfl_fix_soft(e.agno)?;
                    self.free_now(e.agno, e.agbno, e.len)?;
                    // the freed blocks make up for a short AGFL
                    self.agfl_fix_soft(e.agno)?;
                }
            }
            // done items for the intents this transaction replaces, new intents for the rest
            let (old_rui, old_efi) = (rui.take(), core::mem::take(&mut efi));
            if !rmaps.is_empty() {
                rui = Some(self.log_rui(&rmaps)?);
            }
            efi = self.log_efis(&frees)?;
            if let Some(id) = old_rui {
                let v = hdr(LI_RUD, 0, id, 0)?;
                self.xl.log_raw(self.tp, Key::Done(id), try_one(v)?)?;
            }
            self.done_efis(old_efi)?;
            if rmaps.is_empty() && frees.is_empty() {
                return Ok(());
            }
            self.roll(false, d.roll_bytes)?;
        }
    }
}
