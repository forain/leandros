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
//! u64 }.
use crate::items::*;
use crate::space::*;
use crate::write::*;
use crate::*;
use alloc::vec::Vec;
use xfs_core::allocfmt::*;

/// rui extent types and flag bits. derived: low byte of me_flags in logs of Linux rmap changes.
pub const RUI_MAP: u32 = 1;
pub const RUI_UNMAP: u32 = 3;
pub const RUI_ALLOC: u32 = 7;
pub const RUI_FREE: u32 = 8;
pub const RUI_ATTR_FORK: u32 = 0x1000_0000;
pub const RUI_BMBT: u32 = 0x2000_0000;
pub const RUI_UNWRITTEN: u32 = 0x4000_0000;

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
}

/// The queue of deferred operations of one transaction chain.
#[derive(Debug, Clone)]
pub struct Dfops {
    frees: Vec<Extent>,
    rmaps: Vec<RmapWork>,
    /// Force the log after the intents' transaction commits (tests: a crash can then fall between
    /// the intents and the work).
    pub force_after_intents: bool,
    /// Log reservation (payload bytes) of the rolled transactions.
    pub roll_bytes: u32,
}

impl Default for Dfops {
    fn default() -> Self {
        Dfops { frees: Vec::new(), rmaps: Vec::new(), force_after_intents: false, roll_bytes: 65536 }
    }
}

impl Dfops {
    pub fn new() -> Dfops {
        Dfops::default()
    }
    pub fn free(&mut self, e: Extent) {
        self.frees.push(e);
    }
    pub fn rmap(&mut self, op: RmapOp, e: Extent, owner: u64, off: u64) {
        self.rmaps.push(RmapWork { op, e, owner, off });
    }
    pub fn is_empty(&self) -> bool {
        self.frees.is_empty() && self.rmaps.is_empty()
    }
}

fn hdr(ty: u16, n: u32, id: u64) -> Vec<u8> {
    let mut v = Vec::with_capacity(16);
    v.extend_from_slice(&ty.to_le_bytes());
    v.extend_from_slice(&1u16.to_le_bytes());
    v.extend_from_slice(&n.to_le_bytes());
    v.extend_from_slice(&id.to_le_bytes());
    v
}

impl<'a, D: LogDev> Alloc<'a, D> {
    fn fsb(&self, e: &Extent) -> u64 {
        ((e.agno as u64) << self.xl.sb.agblklog) | e.agbno as u64
    }

    fn ext_region(&self, ty: u16, id: u64, frees: &[Extent]) -> Vec<u8> {
        let mut v = hdr(ty, frees.len() as u32, id);
        for e in frees {
            v.extend_from_slice(&self.fsb(e).to_le_bytes());
            v.extend_from_slice(&e.len.to_le_bytes());
            v.extend_from_slice(&0u32.to_le_bytes());
        }
        v
    }

    fn rui_region(&self, ty: u16, id: u64, w: &[RmapWork]) -> Vec<u8> {
        let mut v = hdr(ty, w.len() as u32, id);
        for r in w {
            let special = special_owner(r.owner);
            let mut ty = match (r.op, special) {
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
        v
    }

    /// Commit the running transaction and start a new one: its changes sit in the CIL, nothing
    /// is held any more.
    pub fn roll(&mut self, force: bool, bytes: u32) -> Result<()> {
        let old = core::mem::replace(self.tp, Txn::null());
        self.xl.trans_commit(old)?;
        if force {
            self.xl.log_force()?;
        }
        *self.tp = self.xl.trans_alloc(bytes)?;
        Ok(())
    }

    /// Run every queued operation to completion: intents in the running transaction, the work and
    /// the done items in the transaction it rolls into. The running transaction at return is the
    /// one holding the last done items, still open for the caller's remaining changes.
    pub fn finish(&mut self, d: &mut Dfops) -> Result<()> {
        if d.is_empty() {
            return Ok(());
        }
        let mut frees = core::mem::take(&mut d.frees);
        frees.sort_by_key(|e| (e.agno, e.agbno));
        let mut rmaps = core::mem::take(&mut d.rmaps);
        rmaps.sort_by_key(|r| (r.e.agno, r.e.agbno));
        // the RUI first: recovery finishes the unfinished intents in log order, and the
        // reverse-mapping change must precede the free-space change (see the module comment)
        let rui = if rmaps.is_empty() { None } else { Some(self.xl.new_intent_id()) };
        let efi = if frees.is_empty() { None } else { Some(self.xl.new_intent_id()) };
        if let Some(id) = rui {
            let r = self.rui_region(LI_RUI, id, &rmaps);
            self.xl.log_raw(self.tp, Key::Intent(id), alloc::vec![r]);
        }
        if let Some(id) = efi {
            let r = self.ext_region(LI_EFI, id, &frees);
            self.xl.log_raw(self.tp, Key::Intent(id), alloc::vec![r]);
        }
        self.roll(d.force_after_intents, d.roll_bytes)?;
        if let Some(id) = rui {
            for r in &rmaps {
                self.xl.lock_ag(self.tp, r.e.agno)?;
                self.agfl_fix(r.e.agno)?;
                match r.op {
                    RmapOp::Map => self.rmap_map(r.e.agno, r.e.agbno, r.e.len, r.owner, r.off)?,
                    RmapOp::Unmap => self.rmap_unmap(r.e.agno, r.e.agbno, r.e.len, r.owner, r.off)?,
                }
            }
            let mut v = Vec::with_capacity(16);
            v.extend_from_slice(&LI_RUD.to_le_bytes());
            v.extend_from_slice(&1u16.to_le_bytes());
            v.extend_from_slice(&0u32.to_le_bytes());
            v.extend_from_slice(&id.to_le_bytes());
            self.xl.log_raw(self.tp, Key::Done(id), alloc::vec![v]);
        }
        if let Some(id) = efi {
            for e in &frees {
                self.xl.lock_ag(self.tp, e.agno)?;
                self.agfl_fix(e.agno)?;
                self.free_now(e.agno, e.agbno, e.len)?;
            }
            let r = self.ext_region(LI_EFD, id, &frees);
            self.xl.log_raw(self.tp, Key::Done(id), alloc::vec![r]);
        }
        Ok(())
    }
}
