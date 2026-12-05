//! Per-client page-table contexts (`v3d/ctx.rs`): who sees which mapping, ordering of object free
//! vs flush, global spans, zombie contexts, ENOMEM fail-closed, and a mock MMU walk.
use crate::v3d::ctx::*;
use crate::v3d::mmu::{self, MmuError, PTE_VALID};
use std::cell::RefCell;

const N: usize = 4096; // 16 MiB of VA per host table
const KPA: u64 = 0x0100_0000;

struct HostMem { tabs: Vec<Option<Vec<u32>>>, pas: Vec<u64>, fail: bool, freed: Vec<usize> }
impl HostMem {
    fn new() -> Self { HostMem { tabs: vec![Some(vec![0; N])], pas: vec![KPA], fail: false, freed: vec![] } }
}
impl PtMem for HostMem {
    fn alloc(&mut self) -> Option<(u64, usize)> {
        if self.fail { return None; }
        let tok = self.tabs.len();
        self.tabs.push(Some(vec![0; N]));
        let pa = KPA + 0x10_0000 * tok as u64;
        self.pas.push(pa);
        Some((pa, tok))
    }
    fn table(&mut self, t: usize) -> &mut [u32] { self.tabs[t].as_mut().unwrap() }
    fn free(&mut self, t: usize) { self.tabs[t] = None; self.freed.push(t); }
}

fn ctxs() -> Ctxs<HostMem> { Ctxs::new(HostMem::new(), KPA) }
fn ok() -> Result<(), MmuError> { Ok(()) }
fn mapped(c: &mut Ctxs<HostMem>, r: CtxRef, va: u64) -> bool {
    let t = c.mem.pas.iter().position(|&p| p == r.pt_pa).unwrap_or(0);
    c.mem.tabs[t].as_ref().map_or(false, |tb| tb[(va >> 12) as usize] & PTE_VALID != 0)
}
fn kmapped(c: &Ctxs<HostMem>, va: u64) -> bool { c.mem.tabs[0].as_ref().unwrap()[(va >> 12) as usize] & PTE_VALID != 0 }

/// The host analogue of the GPU: translate `va` through the table `base_pa` names.
fn walk(c: &Ctxs<HostMem>, base_pa: u64, va: u64) -> Option<u64> {
    let t = c.mem.pas.iter().position(|&p| p == base_pa)?;
    let pte = c.mem.tabs[t].as_ref()?[(va >> 12) as usize];
    if pte & PTE_VALID == 0 { return None; }
    Some(((pte & mmu::PTE_PFN_MASK) as u64) << 12 | (va & 0xfff))
}

#[test]
fn map_is_visible_to_its_client_only() {
    let mut c = ctxs();
    let a = c.ctx_for(1).unwrap();
    let b = c.ctx_for(2).unwrap();
    assert_ne!(a.pt_pa, b.pt_pa);
    c.map_obj(1, 10, 0x10000, 0x8000_0000, 0x4000, &mut ok).unwrap();
    assert!(mapped(&mut c, a, 0x10000) && mapped(&mut c, a, 0x13000));
    assert!(!mapped(&mut c, b, 0x10000), "other client must not see it");
    assert!(!kmapped(&c, 0x10000), "kernel table must not see it");
}

#[test]
fn map_is_idempotent_per_object_and_context() {
    let mut c = ctxs();
    let mut flushes = 0;
    c.map_obj(1, 10, 0x10000, 0x8000_0000, 0x1000, &mut || { flushes += 1; Ok(()) }).unwrap();
    c.map_obj(1, 10, 0x10000, 0x8000_0000, 0x1000, &mut || { flushes += 1; Ok(()) }).unwrap();
    assert_eq!(flushes, 1);
}

#[test]
fn global_span_is_everywhere_including_later_contexts() {
    let mut c = ctxs();
    let a = c.ctx_for(1).unwrap();
    c.map_global(0x40000, 0x9000_0000, 0x4_0000, &mut ok).unwrap();
    assert!(kmapped(&c, 0x40000) && mapped(&mut c, a, 0x40000) && mapped(&mut c, a, 0x7f000));
    let b = c.ctx_for(2).unwrap();
    assert!(mapped(&mut c, b, 0x40000), "a context created afterwards gets the span");
    c.unmap_global(0x40000, 0x4_0000, &mut ok).unwrap();
    assert!(!kmapped(&c, 0x40000) && !mapped(&mut c, a, 0x40000) && !mapped(&mut c, b, 0x40000));
    let d = c.ctx_for(3).unwrap();
    assert!(!mapped(&mut c, d, 0x40000), "an unmapped span is not copied into new contexts");
}

#[test]
fn import_maps_into_importer_and_free_clears_all_before_the_flush() {
    let mut c = ctxs();
    let (a, b) = (c.ctx_for(1).unwrap(), c.ctx_for(2).unwrap());
    c.map_obj(1, 10, 0x20000, 0x8100_0000, 0x2000, &mut ok).unwrap();
    c.map_obj(2, 10, 0x20000, 0x8100_0000, 0x2000, &mut ok).unwrap();
    assert!(mapped(&mut c, a, 0x20000) && mapped(&mut c, b, 0x20000));
    // At the flush every PTE must already be gone: the caller frees the VA after it returns.
    let snap = RefCell::new(vec![]);
    let (pa_a, pa_b) = (a.pt_pa, b.pt_pa);
    {
        let cref: *const Ctxs<HostMem> = &c;
        c.free_obj(10, &mut || {
            let cc = unsafe { &*cref };
            snap.borrow_mut().push((walk(cc, pa_a, 0x20000), walk(cc, pa_b, 0x20000)));
            Ok(())
        }).unwrap();
    }
    assert_eq!(*snap.borrow(), vec![(None, None)], "cleared before the flush");
    assert!(!mapped(&mut c, a, 0x21000) && !mapped(&mut c, b, 0x21000));
}

#[test]
fn failed_flush_leaves_no_pte() {
    let mut c = ctxs();
    let a = c.ctx_for(1).unwrap();
    let mut n = 0;
    let r = c.map_obj(1, 10, 0x30000, 0x8000_0000, 0x1000, &mut || {
        n += 1;
        if n == 1 { Err(MmuError::FlushTimeout(mmu::FlushStage::Tlb)) } else { Ok(()) }
    });
    assert_eq!(r, Err(CtxError::Mmu(MmuError::FlushTimeout(mmu::FlushStage::Tlb))));
    assert!(!mapped(&mut c, a, 0x30000));
}

#[test]
fn no_memory_fails_closed() {
    let mut c = ctxs();
    c.mem.fail = true;
    assert_eq!(c.ctx_for(5), Err(CtxError::NoMemory));
    assert_eq!(c.map_obj(5, 1, 0x1000, 0x8000_0000, 0x1000, &mut ok), Err(CtxError::NoMemory));
    assert!(!kmapped(&c, 0x1000), "never falls back to a shared table");
    assert_eq!(c.live(), 0);
}

#[test]
fn context_cap() {
    let mut c = ctxs();
    for i in 0..MAX_CTX as u32 { c.ctx_for(i + 1).unwrap(); }
    assert_eq!(c.ctx_for(9999), Err(CtxError::TooMany));
}

#[test]
fn zombie_survives_until_last_job_reaped_and_switches_off_if_current() {
    let mut c = ctxs();
    let r = c.acquire(7).unwrap();
    c.close_open(7);
    assert_eq!(c.zombies(), 1);
    let mut asked = vec![];
    assert_eq!(c.sweep(&mut |pa| { asked.push(pa); true }), 0, "a queued job keeps the table");
    assert!(asked.is_empty());
    // Same open id again gets a FRESH context (never the zombie).
    let r2 = c.ctx_for(7).unwrap();
    assert_ne!(r2.pt_pa, r.pt_pa);
    c.release(r);
    // The zombie is the live table: the sweep must be told so it can switch away first.
    let mut asked = vec![];
    assert_eq!(c.sweep(&mut |pa| { asked.push(pa); true }), 1);
    assert_eq!(asked, vec![r.pt_pa]);
    assert_eq!(c.mem.freed.len(), 1);
    // If the switch away fails the zombie is kept.
    let r3 = c.acquire(8).unwrap();
    c.close_open(8);
    c.release(r3);
    assert_eq!(c.sweep(&mut |_| false), 0);
    assert_eq!(c.zombies(), 1);
}

#[test]
fn stale_ref_after_slot_reuse_is_ignored() {
    let mut c = ctxs();
    let r = c.acquire(1).unwrap();
    c.close_open(1);
    c.release(r);
    c.sweep(&mut |_| true);
    let r2 = c.acquire(2).unwrap(); // reuses the slot with a new generation
    assert_eq!(r2.slot, r.slot);
    assert_ne!(r2.gen, r.gen);
    c.release(r); // a double release of the old ref must not touch the new context
    c.close_open(2);
    assert_eq!(c.sweep(&mut |_| true), 0, "r2 is still referenced");
}

#[test]
fn mock_mmu_walk_cross_write_faults_and_own_write_lands() {
    let mut c = ctxs();
    let (a, b) = (c.ctx_for(1).unwrap(), c.ctx_for(2).unwrap());
    c.map_obj(1, 1, 0x10000, 0x8000_0000, 0x4000, &mut ok).unwrap(); // A's BO
    c.map_obj(2, 2, 0x50000, 0x8000_8000, 0x4000, &mut ok).unwrap(); // B's BO
    // The MMU holds A's table: A's own VA translates, B's VA is PT_INVALID.
    assert_eq!(walk(&c, a.pt_pa, 0x10010), Some(0x8000_0010));
    assert_eq!(walk(&c, a.pt_pa, 0x50010), None, "A writing B's VA faults");
    assert_eq!(walk(&c, b.pt_pa, 0x50010), Some(0x8000_8010), "the same write from B lands");
    assert_eq!(walk(&c, b.pt_pa, 0x10010), None);
}
