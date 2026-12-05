//! Per-client V3D page-table contexts (lane v3dmmu). Pure logic over a [`PtMem`] so the host tests
//! (`drivers/v3d-tests`) run exactly the code the kernel runs.
//!
//! MODEL. The GPU VA namespace stays global (one allocator, one VA per object, GET_BO_OFFSET
//! unchanged); only VISIBILITY is per client. V3D 7.1 has ONE page-table base register, so
//! confinement = one table per DRM open, switched at job start (`queue.rs`). Slot 0 is the KERNEL
//! context (the table programmed at boot / after reset / when idle): it holds kernel mappings
//! (overflow chunks, self-test BOs) only. Kernel mappings ("global spans") are also copied into
//! every client table.
//!
//! LIFECYCLE. CREATE_BO maps into the creating open's table; a PRIME import maps into the
//! importer's. GEM_CLOSE unmaps nothing: a mapping lives until the OBJECT dies (`free_obj`, which
//! clears the PTEs in every table, flushes, and only then lets the caller free the VA) or the
//! context dies. A closed open's context is zombified; its table is freed once its last queued job
//! is reaped and it is not the table in `MMU_PT_PA_BASE` (see [`Ctxs::sweep`]).
use super::mmu::{self, MmuError};
use alloc::collections::BTreeMap;
use alloc::vec::Vec;

/// Live client contexts (not counting the kernel one).
pub const MAX_CTX: usize = 64;

/// Where tables come from: the kernel (buddy + WC ioremap) or a host test (small `Vec`s).
pub trait PtMem {
    /// A zeroed table. `(pa, token)`; token 0 is reserved for the kernel table.
    fn alloc(&mut self) -> Option<(u64, usize)>;
    fn table(&mut self, token: usize) -> &mut [u32];
    fn free(&mut self, token: usize);
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CtxError {
    /// No memory for a table (fail closed: callers answer ENOMEM, never share a table).
    NoMemory,
    TooMany,
    Mmu(MmuError),
}

/// What a queued job carries: which table it runs under. `pt_pa == 0` = the kernel context.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct CtxRef {
    pub slot: u32,
    pub gen: u32,
    pub pt_pa: u64,
}

impl CtxRef {
    pub const KERNEL: CtxRef = CtxRef { slot: 0, gen: 0, pt_pa: 0 };
    pub fn is_kernel(&self) -> bool { self.pt_pa == 0 }
}

struct Slot {
    open_id: u32,
    gen: u32,
    pa: u64,
    token: usize,
    refs: u32,
    dead: bool,
    used: bool,
}

#[derive(Clone, Copy)]
struct Span {
    va: u64,
    pa: u64,
    bytes: u64,
}

struct ObjMap {
    va: u64,
    bytes: u64,
    /// (slot, gen) of every context holding this object.
    ctxs: Vec<(u32, u32)>,
}

pub struct Ctxs<M: PtMem> {
    pub mem: M,
    kernel_pa: u64,
    slots: Vec<Slot>,
    spans: Vec<Span>,
    objs: BTreeMap<u32, ObjMap>,
    next_gen: u32,
    pub created: u64,
    pub destroyed: u64,
}

impl<M: PtMem> Ctxs<M> {
    pub fn new(mem: M, kernel_pa: u64) -> Self {
        Ctxs {
            mem, kernel_pa, slots: Vec::new(), spans: Vec::new(), objs: BTreeMap::new(),
            next_gen: 1, created: 0, destroyed: 0,
        }
    }

    pub fn kernel_pa(&self) -> u64 { self.kernel_pa }

    /// Contexts alive (zombies included) excluding the kernel one.
    pub fn live(&self) -> usize { self.slots.iter().filter(|s| s.used).count() }

    fn find(&self, open_id: u32) -> Option<usize> {
        self.slots.iter().position(|s| s.used && !s.dead && s.open_id == open_id)
    }

    fn slot_ok(&self, slot: u32, gen: u32) -> bool {
        self.slots.get(slot as usize).map_or(false, |s| s.used && s.gen == gen)
    }

    fn make_ref(&self, idx: usize) -> CtxRef {
        let s = &self.slots[idx];
        CtxRef { slot: idx as u32, gen: s.gen, pt_pa: s.pa }
    }

    /// The context of `open_id`, created on first use (all global spans copied in).
    pub fn ctx_for(&mut self, open_id: u32) -> Result<CtxRef, CtxError> {
        if let Some(i) = self.find(open_id) { return Ok(self.make_ref(i)); }
        if self.live() >= MAX_CTX { return Err(CtxError::TooMany); }
        let (pa, token) = self.mem.alloc().ok_or(CtxError::NoMemory)?;
        for sp in self.spans.clone() {
            let t = self.mem.table(token);
            if let Err(e) = mmu::fill_ptes(t, sp.va, sp.pa, sp.bytes, false) {
                self.mem.free(token);
                return Err(CtxError::Mmu(e));
            }
        }
        let gen = self.next_gen;
        self.next_gen = self.next_gen.wrapping_add(1).max(1);
        let slot = Slot { open_id, gen, pa, token, refs: 0, dead: false, used: true };
        // Slot index 0 is the kernel context: client slots start at 1.
        let idx = match self.slots.iter().skip(1).position(|s| !s.used) {
            Some(p) => { self.slots[p + 1] = slot; p + 1 }
            None => {
                if self.slots.is_empty() {
                    self.slots.push(Slot { open_id: 0, gen: 0, pa: self.kernel_pa, token: 0, refs: 0, dead: false, used: false });
                }
                self.slots.push(slot);
                self.slots.len() - 1
            }
        };
        self.created += 1;
        Ok(self.make_ref(idx))
    }

    /// `ctx_for` plus one job reference (dropped by [`release`](Self::release) at reap).
    pub fn acquire(&mut self, open_id: u32) -> Result<CtxRef, CtxError> {
        let r = self.ctx_for(open_id)?;
        self.slots[r.slot as usize].refs += 1;
        Ok(r)
    }

    pub fn release(&mut self, r: CtxRef) {
        if r.is_kernel() || !self.slot_ok(r.slot, r.gen) { return; }
        let s = &mut self.slots[r.slot as usize];
        s.refs = s.refs.saturating_sub(1);
    }

    /// Map `obj` (`va`, `bytes` at `pa`) into the context of `open_id`. Idempotent per
    /// (object, context). `flush` runs the MMU cache flush + TLB clear after the PTE writes.
    pub fn map_obj(&mut self, open_id: u32, obj: u32, va: u64, pa: u64, bytes: u64,
                   flush: &mut dyn FnMut() -> Result<(), MmuError>) -> Result<(), CtxError> {
        let r = self.ctx_for(open_id)?;
        if let Some(o) = self.objs.get(&obj) {
            if o.ctxs.iter().any(|&(s, g)| s == r.slot && g == r.gen) { return Ok(()); }
        }
        let token = self.slots[r.slot as usize].token;
        mmu::fill_ptes(self.mem.table(token), va, pa, bytes, false).map_err(CtxError::Mmu)?;
        if let Err(e) = flush() {
            // The caller frees the object on error: its PTEs must not survive.
            let _ = mmu::clear_ptes(self.mem.table(token), va, bytes);
            let _ = flush();
            return Err(CtxError::Mmu(e));
        }
        let o = self.objs.entry(obj).or_insert(ObjMap { va, bytes, ctxs: Vec::new() });
        o.ctxs.push((r.slot, r.gen));
        Ok(())
    }

    /// The object died: clear its PTEs in every context holding it, flush, and only then may the
    /// caller free the VA (no stale PTE survives VA reuse).
    pub fn free_obj(&mut self, obj: u32, flush: &mut dyn FnMut() -> Result<(), MmuError>) -> Result<(), CtxError> {
        let o = match self.objs.remove(&obj) { Some(o) => o, None => return Ok(()) };
        for (s, g) in o.ctxs {
            if !self.slot_ok(s, g) { continue; }
            let token = self.slots[s as usize].token;
            let _ = mmu::clear_ptes(self.mem.table(token), o.va, o.bytes);
        }
        flush().map_err(CtxError::Mmu)
    }

    /// Kernel mapping (overflow chunk, self-test BO): kernel table, every client table, and every
    /// client table created later.
    pub fn map_global(&mut self, va: u64, pa: u64, bytes: u64,
                      flush: &mut dyn FnMut() -> Result<(), MmuError>) -> Result<(), CtxError> {
        let tokens: Vec<usize> = core::iter::once(0usize)
            .chain(self.slots.iter().skip(1).filter(|s| s.used).map(|s| s.token)).collect();
        for (i, &t) in tokens.iter().enumerate() {
            if let Err(e) = mmu::fill_ptes(self.mem.table(t), va, pa, bytes, false) {
                for &u in &tokens[..i] { let _ = mmu::clear_ptes(self.mem.table(u), va, bytes); }
                return Err(CtxError::Mmu(e));
            }
        }
        if let Err(e) = flush() {
            for &t in &tokens { let _ = mmu::clear_ptes(self.mem.table(t), va, bytes); }
            let _ = flush();
            return Err(CtxError::Mmu(e));
        }
        self.spans.push(Span { va, pa, bytes });
        Ok(())
    }

    pub fn unmap_global(&mut self, va: u64, bytes: u64,
                        flush: &mut dyn FnMut() -> Result<(), MmuError>) -> Result<(), CtxError> {
        let tokens: Vec<usize> = core::iter::once(0usize)
            .chain(self.slots.iter().skip(1).filter(|s| s.used).map(|s| s.token)).collect();
        for &t in &tokens { let _ = mmu::clear_ptes(self.mem.table(t), va, bytes); }
        self.spans.retain(|s| s.va != va);
        flush().map_err(CtxError::Mmu)
    }

    /// The open closed: its context becomes a zombie (no new objects, no new jobs).
    pub fn close_open(&mut self, open_id: u32) {
        if let Some(i) = self.find(open_id) { self.slots[i].dead = true; }
    }

    /// Frees every zombie with no queued job. `on_current(pt_pa)` must make sure the table is not
    /// the one in `MMU_PT_PA_BASE` (switch to the kernel table) and return false if it could not;
    /// that zombie is kept for the next sweep. Returns the number freed.
    pub fn sweep(&mut self, on_current: &mut dyn FnMut(u64) -> bool) -> usize {
        let mut n = 0;
        for i in 1..self.slots.len() {
            let (used, dead, refs, pa, token) = {
                let s = &self.slots[i];
                (s.used, s.dead, s.refs, s.pa, s.token)
            };
            if !used || !dead || refs != 0 { continue; }
            if !on_current(pa) { continue; }
            self.mem.free(token);
            self.slots[i].used = false;
            self.destroyed += 1;
            n += 1;
        }
        n
    }

    /// Zombies waiting for a sweep (stats / tests).
    pub fn zombies(&self) -> usize { self.slots.iter().filter(|s| s.used && s.dead).count() }
}
