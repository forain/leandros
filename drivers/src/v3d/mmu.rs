//! V3D 7.1 MMU: one flat table of 2^20 32-bit PTEs (4 MiB, physically contiguous) that maps the
//! GPU's 32-bit virtual space in 4 KiB pages, plus the MMU cache / TLB flush that must follow
//! every PTE change. Linux reference: `drivers/gpu/drm/v3d/v3d_mmu.c`.
//!
//! The pure part (PTE encoding, table fill/clear, the enable and flush register sequences) is
//! written against [`V3dRegs`] and a [`Clock`] so it runs on the host
//! (`drivers/v3d-tests`). The hardware glue (`hw`, feature `rpi5`) owns the real table, the
//! scratch page and the hooks CREATE_BO / BO free call.
//!
//! COHERENCY. V3D is not cache-coherent with the CPUs (no `dma-coherent` in the DT). The table is
//! written only through a Normal-NC alias; its cacheable HHDM alias is cleaned and invalidated
//! once, after zeroing, so no dirty line can later be evicted over a PTE. BO pages get the same
//! treatment when they are mapped, and BO user mmaps are already write-combine
//! (`blob_map_cache_type`).

use super::regs::V3dRegs;

// ── Hub registers ───────────────────────────────────────────────────────────
pub const MMUC_CONTROL: u32 = 0x1000;
pub const MMUC_CONTROL_ENABLE: u32 = 1 << 0;
pub const MMUC_CONTROL_FLUSH: u32 = 1 << 1;
pub const MMUC_CONTROL_FLUSHING: u32 = 1 << 2;
/// V3D 7.1 `MMUC_CONTROL.CLEAR`: drop the whole MMU cache (kept for the page-table switch if the
/// stale-TLB test ever needs it).
pub const MMUC_CONTROL_CLEAR: u32 = 1 << 11;

pub const MMU_CTL: u32 = 0x1200;
pub const MMU_CTL_ENABLE: u32 = 1 << 0;
pub const MMU_CTL_TLB_CLEAR: u32 = 1 << 2;
pub const MMU_CTL_TLB_CLEARING: u32 = 1 << 7;
pub const MMU_CTL_WRITE_VIOLATION_INT: u32 = 1 << 10;
pub const MMU_CTL_WRITE_VIOLATION_ABORT: u32 = 1 << 11;
pub const MMU_CTL_WRITE_VIOLATION: u32 = 1 << 12;
pub const MMU_CTL_PT_INVALID_ENABLE: u32 = 1 << 16;
pub const MMU_CTL_PT_INVALID_INT: u32 = 1 << 18;
pub const MMU_CTL_PT_INVALID_ABORT: u32 = 1 << 19;
pub const MMU_CTL_PT_INVALID: u32 = 1 << 20;
pub const MMU_CTL_CAP_EXCEEDED_INT: u32 = 1 << 25;
pub const MMU_CTL_CAP_EXCEEDED_ABORT: u32 = 1 << 26;
pub const MMU_CTL_CAP_EXCEEDED: u32 = 1 << 27;
/// What `v3d_mmu_set_page_table` writes.
pub const MMU_CTL_ON: u32 = MMU_CTL_ENABLE
    | MMU_CTL_PT_INVALID_ENABLE
    | MMU_CTL_PT_INVALID_ABORT
    | MMU_CTL_PT_INVALID_INT
    | MMU_CTL_WRITE_VIOLATION_ABORT
    | MMU_CTL_WRITE_VIOLATION_INT
    | MMU_CTL_CAP_EXCEEDED_ABORT
    | MMU_CTL_CAP_EXCEEDED_INT;

pub const MMU_PT_PA_BASE: u32 = 0x1204;
pub const MMU_VIO_ID: u32 = 0x122c;
pub const MMU_ILLEGAL_ADDR: u32 = 0x1230;
pub const MMU_ILLEGAL_ADDR_ENABLE: u32 = 1 << 31;
pub const MMU_VIO_ADDR: u32 = 0x1234;
pub const MMU_DEBUG_INFO: u32 = 0x1238;

// ── Page table ──────────────────────────────────────────────────────────────
pub const PAGE_SHIFT: u32 = 12;
pub const PAGE_SIZE: u64 = 1 << PAGE_SHIFT;
pub const BIG_PAGE_SIZE: u64 = 64 << 10;
pub const SUPER_PAGE_SIZE: u64 = 1 << 20;
pub const PT_ENTRIES: usize = 1 << 20;
pub const PT_BYTES: usize = PT_ENTRIES * 4;
/// Buddy order of the table: 2^10 pages of 4 KiB = 4 MiB.
pub const PT_ORDER: usize = 10;

pub const PTE_SUPERPAGE: u32 = 1 << 31;
pub const PTE_BIGPAGE: u32 = 1 << 30;
pub const PTE_WRITEABLE: u32 = 1 << 29;
pub const PTE_VALID: u32 = 1 << 28;
/// 24-bit page frame number: physical addresses below 64 GiB.
pub const PTE_PFN_MASK: u32 = 0x00FF_FFFF;

/// Every flush poll is bounded (design note: 100 ms).
pub const FLUSH_TIMEOUT_US: u64 = 100_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PageKind {
    /// 4 KiB.
    Small,
    /// 64 KiB: 16 consecutive PTEs, VA and PA 64 KiB aligned.
    Big,
    /// 1 MiB: 256 consecutive PTEs, VA and PA 1 MiB aligned.
    Super,
}

impl PageKind {
    pub const fn bytes(self) -> u64 {
        match self {
            PageKind::Small => PAGE_SIZE,
            PageKind::Big => BIG_PAGE_SIZE,
            PageKind::Super => SUPER_PAGE_SIZE,
        }
    }
    const fn flag(self) -> u32 {
        match self {
            PageKind::Small => 0,
            PageKind::Big => PTE_BIGPAGE,
            PageKind::Super => PTE_SUPERPAGE,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FlushStage {
    /// MMUC_CONTROL.FLUSHING never cleared.
    Mmuc,
    /// MMU_CTL.TLB_CLEARING never cleared.
    Tlb,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MmuError {
    /// Address not 4 KiB aligned.
    Misaligned,
    /// Physical address beyond the 24-bit PFN (or the MMU's PA width).
    PaTooHigh,
    /// VA range runs off the end of the table.
    OutOfRange,
    FlushTimeout(FlushStage),
    NoMemory,
    /// The MMU was never brought up (probe failed or not run).
    NotReady,
}

impl MmuError {
    /// Short greppable tag for the `[v3d]` boot line.
    pub fn tag(self) -> &'static str {
        match self {
            MmuError::Misaligned => "misaligned",
            MmuError::PaTooHigh => "pa-too-high",
            MmuError::OutOfRange => "out-of-range",
            MmuError::FlushTimeout(FlushStage::Mmuc) => "flush-mmuc-timeout",
            MmuError::FlushTimeout(FlushStage::Tlb) => "flush-tlb-timeout",
            MmuError::NoMemory => "nomem",
            MmuError::NotReady => "not-ready",
        }
    }
}

/// Monotonic microseconds, for bounded polls. The host tests use a fake one.
pub trait Clock {
    fn now_us(&self) -> u64;
}

/// One PTE for the first 4 KiB of a `kind` page at `pa`. The other 15/255 PTEs of a big/super
/// page are this value plus their index (the PFN is the low field).
pub fn pte(pa: u64, kind: PageKind) -> Result<u32, MmuError> {
    if pa & (PAGE_SIZE - 1) != 0 {
        return Err(MmuError::Misaligned);
    }
    let pfn = pa >> PAGE_SHIFT;
    if pfn > PTE_PFN_MASK as u64 {
        return Err(MmuError::PaTooHigh);
    }
    Ok(pfn as u32 | PTE_VALID | PTE_WRITEABLE | kind.flag())
}

/// Largest page kind usable at (`va`, `pa`) with `remaining` bytes left: both addresses aligned
/// to it and the whole page inside the range. Super pages only when `allow_super`.
pub fn choose_kind(va: u64, pa: u64, remaining: u64, allow_super: bool) -> PageKind {
    let fits = |k: PageKind| {
        let b = k.bytes();
        va & (b - 1) == 0 && pa & (b - 1) == 0 && remaining >= b
    };
    if allow_super && fits(PageKind::Super) {
        PageKind::Super
    } else if fits(PageKind::Big) {
        PageKind::Big
    } else {
        PageKind::Small
    }
}

fn range_index(pt_len: usize, va: u64, len: u64) -> Result<(usize, usize), MmuError> {
    if va & (PAGE_SIZE - 1) != 0 {
        return Err(MmuError::Misaligned);
    }
    let pages = len.checked_add(PAGE_SIZE - 1).ok_or(MmuError::OutOfRange)? >> PAGE_SHIFT;
    let first = va >> PAGE_SHIFT;
    let end = first.checked_add(pages).ok_or(MmuError::OutOfRange)?;
    if end > pt_len as u64 {
        return Err(MmuError::OutOfRange);
    }
    Ok((first as usize, pages as usize))
}

/// Write PTEs mapping GPU `va..va+len` to physical `pa..` (contiguous). Validates everything
/// before writing anything. Returns the number of PTEs written.
pub fn fill_ptes(pt: &mut [u32], va: u64, pa: u64, len: u64, allow_super: bool) -> Result<usize, MmuError> {
    let (first, pages) = range_index(pt.len(), va, len)?;
    if pa & (PAGE_SIZE - 1) != 0 {
        return Err(MmuError::Misaligned);
    }
    if pages == 0 {
        return Ok(0);
    }
    pte(pa + ((pages as u64 - 1) << PAGE_SHIFT), PageKind::Small)?;
    let mut i = 0usize;
    while i < pages {
        let off = (i as u64) << PAGE_SHIFT;
        let remaining = ((pages - i) as u64) << PAGE_SHIFT;
        let kind = choose_kind(va + off, pa + off, remaining, allow_super);
        let base = pte(pa + off, kind)?;
        let n = (kind.bytes() >> PAGE_SHIFT) as usize;
        for j in 0..n {
            pt[first + i + j] = base + j as u32;
        }
        i += n;
    }
    Ok(pages)
}

/// Invalidate the PTEs of `va..va+len`. Returns the number cleared.
pub fn clear_ptes(pt: &mut [u32], va: u64, len: u64) -> Result<usize, MmuError> {
    let (first, pages) = range_index(pt.len(), va, len)?;
    for e in &mut pt[first..first + pages] {
        *e = 0;
    }
    Ok(pages)
}

fn poll_clear(read: &dyn Fn() -> u32, mask: u32, clock: &dyn Clock, timeout_us: u64) -> bool {
    let start = clock.now_us();
    loop {
        if read() & mask == 0 {
            return true;
        }
        if clock.now_us().wrapping_sub(start) >= timeout_us {
            return read() & mask == 0;
        }
        core::hint::spin_loop();
    }
}

/// `v3d_mmu_flush_all`: flush the MMU cache, then clear the TLB, each poll bounded.
pub fn flush_all(regs: &dyn V3dRegs, clock: &dyn Clock) -> Result<(), MmuError> {
    barrier();
    regs.hub_w(MMUC_CONTROL, MMUC_CONTROL_FLUSH | MMUC_CONTROL_ENABLE);
    if !poll_clear(&|| regs.hub_r(MMUC_CONTROL), MMUC_CONTROL_FLUSHING, clock, FLUSH_TIMEOUT_US) {
        return Err(MmuError::FlushTimeout(FlushStage::Mmuc));
    }
    regs.hub_w(MMU_CTL, regs.hub_r(MMU_CTL) | MMU_CTL_TLB_CLEAR);
    if !poll_clear(&|| regs.hub_r(MMU_CTL), MMU_CTL_TLB_CLEARING, clock, FLUSH_TIMEOUT_US) {
        return Err(MmuError::FlushTimeout(FlushStage::Tlb));
    }
    Ok(())
}

/// Point the MMU at another page table (per-client contexts): order the PTE stores, write the
/// base, then flush the MMU cache and clear the TLB. `MMU_CTL` is never touched (disabled = bypass).
/// The caller guarantees the GPU is idle (the queue runs one job at a time).
pub fn switch_to(regs: &dyn V3dRegs, pt_pa: u64, clock: &dyn Clock) -> Result<(), MmuError> {
    if pt_pa & (PAGE_SIZE - 1) != 0 { return Err(MmuError::Misaligned); }
    if (pt_pa >> PAGE_SHIFT) > u32::MAX as u64 { return Err(MmuError::PaTooHigh); }
    barrier();
    regs.hub_w(MMU_PT_PA_BASE, (pt_pa >> PAGE_SHIFT) as u32);
    flush_all(regs, clock)
}

/// `v3d_mmu_set_page_table`: point the MMU at the table, arm the fault reporting, send illegal
/// accesses to the scratch page, enable the MMU cache, flush.
pub fn enable(regs: &dyn V3dRegs, pt_pa: u64, scratch_pa: u64, clock: &dyn Clock) -> Result<(), MmuError> {
    if pt_pa & (PAGE_SIZE - 1) != 0 || scratch_pa & (PAGE_SIZE - 1) != 0 {
        return Err(MmuError::Misaligned);
    }
    if (pt_pa >> PAGE_SHIFT) > u32::MAX as u64 || (scratch_pa >> PAGE_SHIFT) > (MMU_ILLEGAL_ADDR_ENABLE - 1) as u64 {
        return Err(MmuError::PaTooHigh);
    }
    regs.hub_w(MMU_PT_PA_BASE, (pt_pa >> PAGE_SHIFT) as u32);
    regs.hub_w(MMU_CTL, MMU_CTL_ON);
    regs.hub_w(MMU_ILLEGAL_ADDR, (scratch_pa >> PAGE_SHIFT) as u32 | MMU_ILLEGAL_ADDR_ENABLE);
    regs.hub_w(MMUC_CONTROL, MMUC_CONTROL_ENABLE);
    flush_all(regs, clock)
}

/// PA width the MMU reports (`MMU_DEBUG_INFO[11:8]` + 30).
pub fn pa_width(regs: &dyn V3dRegs) -> u32 {
    30 + ((regs.hub_r(MMU_DEBUG_INFO) >> 8) & 0xF)
}

/// A page table plus the policy that fills it. Every change is followed by a flush.
pub struct Mmu<'a> {
    pub pt: &'a mut [u32],
    pub allow_super: bool,
    /// Exclusive physical limit (1 << pa_width).
    pub pa_limit: u64,
}

impl<'a> Mmu<'a> {
    pub fn map(&mut self, regs: &dyn V3dRegs, clock: &dyn Clock, va: u64, pa: u64, len: u64) -> Result<usize, MmuError> {
        if pa.checked_add(len).map_or(true, |end| end > self.pa_limit) {
            return Err(MmuError::PaTooHigh);
        }
        let n = fill_ptes(self.pt, va, pa, len, self.allow_super)?;
        if let Err(e) = flush_all(regs, clock) {
            // The caller frees the BO on error, so its PTEs must not survive.
            let _ = clear_ptes(self.pt, va, len);
            let _ = flush_all(regs, clock);
            return Err(e);
        }
        Ok(n)
    }

    pub fn unmap(&mut self, regs: &dyn V3dRegs, clock: &dyn Clock, va: u64, len: u64) -> Result<usize, MmuError> {
        let n = clear_ptes(self.pt, va, len)?;
        flush_all(regs, clock)?;
        Ok(n)
    }
}

/// Orders the CPU's PTE stores (Normal-NC) before the MMIO write that starts a flush.
#[inline]
pub fn barrier() {
    #[cfg(target_arch = "aarch64")]
    unsafe {
        core::arch::asm!("dsb sy", options(nostack, preserves_flags));
    }
    core::sync::atomic::fence(core::sync::atomic::Ordering::SeqCst);
}

#[cfg(all(target_arch = "aarch64", feature = "rpi5"))]
pub use hw::*;

#[cfg(all(target_arch = "aarch64", feature = "rpi5"))]
mod hw {
    use super::*;
    use super::super::ctx::{CtxError, CtxRef, Ctxs, PtMem};
    use crate::kenv::v3d::mm;
    use core::fmt::Write;
    use core::sync::atomic::{AtomicBool, AtomicU32, Ordering};
    use spin::Mutex;

    /// CNTVCT-based clock.
    pub struct CntClock;
    impl Clock for CntClock {
        fn now_us(&self) -> u64 {
            let (v, f): (u64, u64);
            unsafe {
                core::arch::asm!("isb; mrs {}, cntvct_el0", out(reg) v, options(nomem, nostack));
                core::arch::asm!("mrs {}, cntfrq_el0", out(reg) f, options(nomem, nostack));
            }
            if f == 0 { return v; }
            ((v as u128 * 1_000_000) / f as u128) as u64
        }
    }

    /// `dc civac` over a kernel VA range (64-byte lines), then `dsb sy`.
    pub fn dcache_clean_inval(va: usize, len: usize) {
        let mut p = va & !63;
        let end = va + len;
        while p < end {
            unsafe { core::arch::asm!("dc civac, {}", in(reg) p, options(nostack, preserves_flags)); }
            p += 64;
        }
        unsafe { core::arch::asm!("dsb sy", options(nostack, preserves_flags)); }
    }

    /// Fixed-size line buffer for the one-line `[v3d]` reports.
    pub struct LineBuf { buf: [u8; 256], len: usize }
    impl LineBuf {
        pub const fn new() -> Self { LineBuf { buf: [0; 256], len: 0 } }
        pub fn emit(&self) {
            crate::kenv::v3d::serial_debug(core::str::from_utf8(&self.buf[..self.len]).unwrap_or("[v3d] ?\n"));
        }
    }
    impl Write for LineBuf {
        fn write_str(&mut self, s: &str) -> core::fmt::Result {
            let n = s.len().min(self.buf.len() - self.len);
            self.buf[self.len..self.len + n].copy_from_slice(&s.as_bytes()[..n]);
            self.len += n;
            Ok(())
        }
    }

    /// Kernel + client page tables. Token 0 is the kernel table.
    struct HwPtMem {
        pa_limit: u64,
        /// (pa, kva) per token; `None` = free.
        tables: alloc::vec::Vec<Option<(u64, usize)>>,
    }

    impl PtMem for HwPtMem {
        fn alloc(&mut self) -> Option<(u64, usize)> {
            let pa = zeroed_block(PT_ORDER).ok()?;
            if (pa + PT_BYTES) as u64 > self.pa_limit {
                mm::buddy::free(pa, PT_ORDER);
                return None;
            }
            let va = match mm::kva::ioremap(pa as u64, PT_BYTES, mm::kva::CacheMode::WriteCombining) {
                Some(v) => v,
                None => { mm::buddy::free(pa, PT_ORDER); return None; }
            };
            let ent = Some((pa as u64, va));
            let tok = match self.tables.iter().skip(1).position(|t| t.is_none()) {
                Some(p) => { self.tables[p + 1] = ent; p + 1 }
                None => { self.tables.push(ent); self.tables.len() - 1 }
            };
            Some((pa as u64, tok))
        }
        fn table(&mut self, token: usize) -> &mut [u32] {
            let (_, va) = self.tables[token].expect("v3d: live page table");
            unsafe { core::slice::from_raw_parts_mut(va as *mut u32, PT_ENTRIES) }
        }
        fn free(&mut self, token: usize) {
            if token == 0 { return; }
            if let Some((pa, va)) = self.tables[token].take() {
                crate::kenv::v3d::iounmap(va, PT_BYTES);
                mm::buddy::free(pa as usize, PT_ORDER);
            }
        }
    }

    /// The MMU lock: register sequences on the page-table base / flush, PTE writes and the
    /// context table. Lock order: QUEUE -> MMU. Task context takes it with `lock`; the queue's
    /// `arm` (IRQ/tick) only ever `try_lock`s it.
    struct MmuState {
        regs: &'static (dyn V3dRegs + Sync),
        ctxs: Ctxs<HwPtMem>,
    }

    static MMU: Mutex<Option<MmuState>> = Mutex::new(None);
    /// Kernel page table and scratch page, kept for the post-reset re-enable (phase C), lock-free
    /// because a reset runs from the queue's interrupt/tick context.
    static PT_PA: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
    static SCRATCH_PA: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);

    /// After a GPU reset: program the KERNEL page table again and flush. False if never enabled
    /// or the flush timed out.
    pub fn reenable(regs: &dyn V3dRegs) -> bool {
        let pt = PT_PA.load(Ordering::Acquire);
        if pt == 0 { return false; }
        enable(regs, pt, SCRATCH_PA.load(Ordering::Acquire), &CntClock).is_ok()
    }
    static ACTIVE: AtomicBool = AtomicBool::new(false);
    /// Map/unmap calls whose flush failed (the GPU may hold a stale TLB entry).
    pub static FLUSH_FAILURES: AtomicU32 = AtomicU32::new(0);

    /// True once the MMU is enabled on probed hardware. CREATE_BO / free consult it.
    #[inline]
    pub fn active() -> bool { ACTIVE.load(Ordering::Acquire) }

    /// Physical address of the kernel page table (0 until the MMU is up).
    pub fn kernel_pt_pa() -> u64 { PT_PA.load(Ordering::Acquire) }

    fn conv(e: CtxError) -> MmuError {
        match e { CtxError::Mmu(m) => m, CtxError::NoMemory | CtxError::TooMany => MmuError::NoMemory }
    }

    fn note_flush(e: &CtxError) {
        if let CtxError::Mmu(MmuError::FlushTimeout(_)) = e { FLUSH_FAILURES.fetch_add(1, Ordering::Relaxed); }
    }

    /// Runs `f` under the MMU lock, then kicks the queue: an `arm` that found the lock busy left
    /// its job pending.
    fn with_state<R>(f: impl FnOnce(&mut MmuState) -> R) -> Option<R> {
        let r = {
            let mut g = MMU.lock();
            let st = g.as_mut()?;
            Some(f(st))
        };
        super::super::submit::service();
        r
    }

    /// Map a freshly zeroed, physically contiguous KERNEL BO (overflow chunk, self-test BO) at
    /// GPU `va` into the kernel table AND every client table. Its zeroing went through the
    /// cacheable HHDM alias, so that alias is cleaned and invalidated first: the GPU reads memory,
    /// and no dirty line may be evicted later over GPU or write-combined user writes.
    pub fn map_bo(va: u64, pa: u64, len: u64) -> Result<(), MmuError> {
        if !active() { return Err(MmuError::NotReady); }
        dcache_clean_inval(mm::phys_to_virt(pa as usize), len as usize);
        let r = with_state(|st| {
            let regs = st.regs;
            st.ctxs.map_global(va, pa, len, &mut || flush_all(regs, &CntClock))
        }).ok_or(MmuError::NotReady)?;
        if let Err(e) = &r { note_flush(e); }
        r.map_err(conv)
    }

    /// Remove a kernel BO's PTEs everywhere. Must run before its VA is reused or its pages freed.
    pub fn unmap_bo(va: u64, len: u64) {
        if !active() { return; }
        let r = with_state(|st| {
            let regs = st.regs;
            st.ctxs.unmap_global(va, len, &mut || flush_all(regs, &CntClock))
        });
        if let Some(Err(e)) = r {
            note_flush(&e);
            let mut l = LineBuf::new();
            let _ = write!(l, "[v3d] mmu unmap va={:#x} len={:#x} fail {}\n", va, len, conv(e).tag());
            l.emit();
        }
    }

    /// Map client BO `obj` into the context of `open_id` (CREATE_BO / PRIME import / dumb import).
    pub fn client_map(open_id: u32, obj: u32, va: u64, pa: u64, len: u64) -> Result<(), CtxError> {
        if !active() { return Err(CtxError::Mmu(MmuError::NotReady)); }
        dcache_clean_inval(mm::phys_to_virt(pa as usize), len as usize);
        let r = with_state(|st| {
            let regs = st.regs;
            st.ctxs.map_obj(open_id, obj, va, pa, len, &mut || flush_all(regs, &CntClock))
        }).unwrap_or(Err(CtxError::Mmu(MmuError::NotReady)));
        if let Err(e) = &r { note_flush(e); }
        r
    }

    /// The BO died: PTEs out of every context, flushed, before the caller frees the VA.
    pub fn client_free_obj(obj: u32) {
        if !active() { return; }
        let r = with_state(|st| {
            let regs = st.regs;
            st.ctxs.free_obj(obj, &mut || flush_all(regs, &CntClock))
        });
        if let Some(Err(e)) = r { note_flush(&e); }
    }

    /// A job reference on the context of `open_id` (created on first use).
    pub fn ctx_acquire(open_id: u32) -> Result<CtxRef, CtxError> {
        if !active() { return Ok(CtxRef::KERNEL); }
        with_state(|st| st.ctxs.acquire(open_id)).unwrap_or(Err(CtxError::Mmu(MmuError::NotReady)))
    }

    pub fn ctx_release(r: CtxRef) {
        if r.is_kernel() { return; }
        let mut g = MMU.lock();
        if let Some(st) = g.as_mut() { st.ctxs.release(r); }
    }

    pub fn client_close(open_id: u32) {
        let mut g = MMU.lock();
        if let Some(st) = g.as_mut() { st.ctxs.close_open(open_id); SWEEP_DUE.store(true, Ordering::Release); }
    }

    /// A zombie context may be waiting for `sweep`.
    pub fn sweep_due() -> bool { SWEEP_DUE.load(Ordering::Acquire) }
    static SWEEP_DUE: AtomicBool = AtomicBool::new(false);

    /// Free zombie contexts nobody queued a job on. The caller holds the QUEUE lock (order
    /// QUEUE -> MMU) and passes `current` = the table in `MMU_PT_PA_BASE` (0 = kernel); returns
    /// whether it had to switch to the kernel table.
    pub fn sweep(current: &mut u64) -> usize {
        let mut g = MMU.lock();
        let st = match g.as_mut() { Some(s) => s, None => return 0 };
        let regs = st.regs;
        let kpa = PT_PA.load(Ordering::Acquire);
        let n = st.ctxs.sweep(&mut |pa| {
            if *current != pa { return true; }
            if switch_to(regs, kpa, &CntClock).is_err() { return false; }
            *current = 0;
            true
        });
        SWEEP_DUE.store(st.ctxs.zombies() > 0, Ordering::Release);
        n
    }

    /// (live contexts incl. zombies, created, destroyed).
    /// `None` when the MMU lock is busy (callable from the tick).
    pub fn ctx_stats() -> Option<(usize, u64, u64)> {
        let g = MMU.try_lock()?;
        let st = g.as_ref()?;
        Some((st.ctxs.live(), st.ctxs.created, st.ctxs.destroyed))
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum SwitchResult { Done, Busy, Failed }

    /// The queue's job-start switch. `pt_pa == 0` = the kernel table. Never blocks: a busy MMU
    /// lock leaves the job pending (the task path kicks the queue after it unlocks).
    pub fn switch_pt(regs: &dyn V3dRegs, pt_pa: u64) -> SwitchResult {
        let _g = match MMU.try_lock() { Some(g) => g, None => return SwitchResult::Busy };
        let pa = if pt_pa == 0 { PT_PA.load(Ordering::Acquire) } else { pt_pa };
        match switch_to(regs, pa, &CntClock) {
            Ok(()) => SwitchResult::Done,
            Err(_) => { FLUSH_FAILURES.fetch_add(1, Ordering::Relaxed); SwitchResult::Failed }
        }
    }

    /// Ack the sticky MMU fault bits (`MMU_CTL` write-back) under the MMU lock. False if the lock
    /// is busy: the caller retries from the tick.
    pub fn ack_faults(regs: &dyn V3dRegs) -> bool {
        match MMU.try_lock() {
            Some(_g) => { regs.hub_w(MMU_CTL, regs.hub_r(MMU_CTL)); true }
            None => false,
        }
    }

    fn zeroed_block(order: usize) -> Result<usize, MmuError> {
        let pa = mm::buddy::alloc(order).ok_or(MmuError::NoMemory)?;
        let bytes = 4096usize << order;
        let va = mm::phys_to_virt(pa);
        unsafe { core::ptr::write_bytes(va as *mut u8, 0, bytes); }
        dcache_clean_inval(va, bytes);
        Ok(pa)
    }

    fn init_mmu(regs: &'static (dyn V3dRegs + Sync)) -> Result<u64, MmuError> {
        let pa_w = pa_width(regs).min(36);
        let pa_limit = 1u64 << pa_w;
        let pt_pa = zeroed_block(PT_ORDER)?;
        let scratch_pa = match zeroed_block(0) {
            Ok(p) => p,
            Err(e) => { mm::buddy::free(pt_pa, PT_ORDER); return Err(e); }
        };
        if (pt_pa + PT_BYTES) as u64 > pa_limit || scratch_pa as u64 + PAGE_SIZE > pa_limit {
            mm::buddy::free(pt_pa, PT_ORDER);
            mm::buddy::free(scratch_pa, 0);
            return Err(MmuError::PaTooHigh);
        }
        let pt_va = match mm::kva::ioremap(pt_pa as u64, PT_BYTES, mm::kva::CacheMode::WriteCombining) {
            Some(v) => v,
            None => {
                mm::buddy::free(pt_pa, PT_ORDER);
                mm::buddy::free(scratch_pa, 0);
                return Err(MmuError::NoMemory);
            }
        };
        // From here the hardware may hold the table's address: on failure the 4 MiB and the
        // scratch page are deliberately leaked rather than handed back to the allocator.
        enable(regs, pt_pa as u64, scratch_pa as u64, &CntClock)?;
        PT_PA.store(pt_pa as u64, Ordering::Release);
        SCRATCH_PA.store(scratch_pa as u64, Ordering::Release);
        let mut tables = alloc::vec::Vec::new();
        tables.push(Some((pt_pa as u64, pt_va)));
        *MMU.lock() = Some(MmuState { regs, ctxs: Ctxs::new(HwPtMem { pa_limit, tables }, pt_pa as u64) });
        ACTIVE.store(true, Ordering::Release);
        Ok(pt_pa as u64)
    }

    /// Phase B bring-up. Call ONLY after the power/ident probe succeeded; on a failed probe the
    /// caller skips this and the MMU and IRQ lines are never touched. Prints one line:
    /// `[v3d] mmu pt=0x... flush ok; irq hub=282 ok core=281 ok mode=irq`.
    /// Returns true when the MMU is up (the IRQ result is reported, not required).
    pub fn after_probe(regs: &'static (dyn V3dRegs + Sync), ver: u32, va_width: u32) -> bool {
        let mut l = LineBuf::new();
        let ok = match init_mmu(regs) {
            Ok(pt) => { let _ = write!(l, "[v3d] mmu pt={:#x} flush ok; ", pt); true }
            Err(e) => { let _ = write!(l, "[v3d] mmu fail {}; ", e.tag()); false }
        };
        super::super::irq::bring_up(regs, ver, va_width, &mut l);
        let _ = l.write_str("\n");
        l.emit();
        ok
    }
}
