//! Kernel virtual address allocator for device and scattered-page mappings:
//! `ioremap` / `iounmap` and `vmap` / `vunmap`.
//!
//! The HHDM is a fixed alias of physical memory, often built from 1 GiB / 2 MiB
//! pages, and this kernel refuses to split those (x86_64 `ensure_table`
//! fails on a huge entry). It also cannot give one physical range two cache
//! types, and cannot make scattered pages look contiguous. So device and
//! driver mappings get their own window of kernel VA, mapped with 4 KiB PTEs:
//!
//! * x86_64 and aarch64: `KVA_BASE = 0xffff_f000_0000_0000`, `KVA_SIZE` =
//!   256 GiB (top-level slot 480 of the kernel half; HHDM starts at slot 256
//!   on x86_64 / slot 0 of TTBR1 on aarch64, the kernel image is in slot 511).
//! * x86_64 subtlety: every user PML4 *copies* the kernel half at creation, so
//!   the window's PML4 entry must exist before the first user process. `init`
//!   (called from `kernel_main` before the init task) creates it by mapping
//!   and unmapping a probe page; every table below it is then shared.
//! * Allocation is next-fit with a one-page unmapped guard after every
//!   mapping. A range whose unmap flush was acked by every CPU is reused at
//!   once (first fit, neighbours coalesced): a mapping that comes and goes
//!   (a module load/unload cycle) then re-walks the same page tables instead
//!   of leaving a fresh set behind every time. A range whose flush timed out
//!   (x86 waits are bounded) is reused only after the cursor wraps (256 GiB
//!   of allocations), so a CPU that missed the ack cannot be handed a stale
//!   translation of a recycled range.
//! * `iounmap` clears the PTEs and flushes every CPU (x86_64: CR3 reload
//!   broadcast — these PTEs are never global; aarch64: `tlbi vaae1is`).
//!
//! Task context only (takes a spin lock and allocates page tables); not
//! callable from IRQ handlers. Mappings are 4 KiB-granular (no huge pages:
//! a 256 MiB BAR costs 512 KiB of page tables).

extern crate alloc;
use alloc::vec::Vec;
use spin::Mutex;
use crate::paging::PageFlags;

const PAGE: usize = 4096;

pub const KVA_BASE: usize = 0xffff_f000_0000_0000;
pub const KVA_SIZE: usize = 256 << 30;
/// The top 16 GiB of the window belong to `kstack` (guarded kernel stacks);
/// the ioremap/vmap allocator never hands them out, nor the task tables (`tasktab`) and the scattered heap (`vheap`) below them.
pub const KSTACK_RESERVE: usize = 16 << 30;

/// Cache attribute of a mapping.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u32)]
pub enum CacheMode {
    /// Strongly ordered, uncached: MMIO registers. x86_64 PCD (PAT UC-,
    /// which MTRR UC for MMIO makes UC); aarch64 Device-nGnRnE.
    Uncached = 0,
    /// Write-combining: framebuffers / apertures written in bulk. x86_64 PAT
    /// entry 5 (WC; falls back to UC- if PAT could not be programmed);
    /// aarch64 Normal Non-cacheable.
    WriteCombining = 1,
    /// Normal cached memory (RAM, e.g. scattered DMA pages on coherent
    /// platforms).
    WriteBack = 2,
    /// Normal cached memory with the MTE Tagged attribute (aarch64 MAIR index 4; same as WriteBack elsewhere).
    Tagged = 3,
}

impl CacheMode {
    fn flags(self) -> PageFlags {
        let base = PageFlags::PRESENT | PageFlags::WRITABLE;
        match self {
            CacheMode::Uncached => base | PageFlags::MMIO | PageFlags::NOCACHE,
            CacheMode::WriteCombining => base | PageFlags::WRITECOMBINE,
            CacheMode::WriteBack => base,
            CacheMode::Tagged => base | PageFlags::TAGGED,
        }
    }
    pub fn from_u32(v: u32) -> CacheMode {
        match v { 1 => CacheMode::WriteCombining, 2 => CacheMode::WriteBack, 3 => CacheMode::Tagged, _ => CacheMode::Uncached }
    }
}

struct Region { va: usize, pages: usize }

struct State {
    ready: bool,
    /// Next-fit cursor (offset from KVA_BASE).
    cursor: usize,
    /// Live mappings (va of first page, pages mapped, excluding the guard).
    live: Vec<Region>,
    /// Freed ranges (offset, pages incl. guard) whose flush may not have reached every CPU:
    /// reused only after the cursor wraps.
    free: Vec<(usize, usize)>,
    /// Freed ranges (offset, pages incl. guard) whose flush was acked everywhere: reused first.
    reuse: Vec<(usize, usize)>,
    mapped_pages: usize,
    /// Unmaps whose shootdown not every CPU acknowledged in time. Each waits on its OWN ticket (acks
    /// latch); its VA range and frames are reused/freed only after the ticket completes.
    parked: Vec<Parked>,
    /// Frames freed by `free_frames` while a drain had every parked entry taken out.
    orphans: Vec<(usize, usize, FreeFn)>,
}

/// How a parked buddy block is finally released.
pub type FreeFn = fn(usize, usize);
pub fn buddy_free(p: usize, o: usize) { crate::buddy::free(p, o); }

struct Parked {
    t: crate::paging::FlushTicket,
    /// (offset from KVA_BASE, pages incl. guard)
    ranges: Vec<(usize, usize)>,
    /// (phys, order, free fn)
    frames: Vec<(usize, usize, FreeFn)>,
}
static PARKED_LEN: core::sync::atomic::AtomicUsize = core::sync::atomic::AtomicUsize::new(0);

/// Test knob: treat every kva unmap shootdown as unacked (it is parked until a later drain polls it).
static FORCE_UNACKED: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);
pub fn set_force_unacked(on: bool) { FORCE_UNACKED.store(on, core::sync::atomic::Ordering::Relaxed); }
/// Test knob: `drain` takes its usual path (lock and all) but finds every parked entry still pending.
static HOLD_PARKED: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);
pub fn set_hold_parked(on: bool) { HOLD_PARKED.store(on, core::sync::atomic::Ordering::Relaxed); }
/// Frames currently parked behind an unacked shootdown.
pub fn parked_frames() -> usize { STATE.lock().parked.iter().flat_map(|p| p.frames.iter()).map(|&(_, o, _)| 1usize << o).sum() }
/// VA ranges currently parked behind an unacked shootdown.
pub fn parked() -> usize { STATE.lock().parked.iter().map(|p| p.ranges.len()).sum() }

static STATE: Mutex<State> = Mutex::new(State {
    ready: false, cursor: 0, live: Vec::new(), free: Vec::new(), reuse: Vec::new(), mapped_pages: 0, parked: Vec::new(), orphans: Vec::new(),
});

/// Create the window's top-level table entry in the kernel root. Call once,
/// after paging is up and before any user address space exists.
pub fn init() -> bool {
    let root = crate::paging::get_kernel_root();
    // Probe: map one page at the base (allocates the intermediate tables in
    // the kernel root), then remove the leaf. The tables stay.
    let probe = match crate::buddy::alloc(0) { Some(p) => p, None => return false };
    let ok = unsafe { crate::paging::map_page(root, KVA_BASE, probe, PageFlags::PRESENT | PageFlags::WRITABLE) };
    if ok {
        unsafe { crate::paging::unmap_page(root, KVA_BASE); }
        crate::paging::tlb_flush_local_page(KVA_BASE);
    }
    crate::buddy::free(probe, 0);
    let mut st = STATE.lock();
    st.ready = ok;
    // Start one page in, so a NULL-ish offset bug never lands on a mapping.
    st.cursor = PAGE;
    ok
}

fn alloc_range(st: &mut State, pages: usize) -> Option<usize> {
    let need = pages + 1; // + guard
    for i in 0..st.reuse.len() {
        let (off, n) = st.reuse[i];
        if n >= need {
            if n == need { st.reuse.swap_remove(i); } else { st.reuse[i] = (off + need * PAGE, n - need); }
            return Some(KVA_BASE + off);
        }
    }
    let total = (KVA_SIZE - KSTACK_RESERVE - crate::tasktab::SIZE - crate::vheap::SIZE) / PAGE;
    if st.cursor / PAGE + need <= total {
        let off = st.cursor;
        st.cursor += need * PAGE;
        return Some(KVA_BASE + off);
    }
    // Wrapped: first fit in the free list.
    for i in 0..st.free.len() {
        let (off, n) = st.free[i];
        if n >= need {
            if n == need { st.free.swap_remove(i); } else { st.free[i] = (off + need * PAGE, n - need); }
            return Some(KVA_BASE + off);
        }
    }
    None
}

fn flush_kernel_range(va: usize, pages: usize) {
    #[cfg(target_arch = "x86_64")]
    { let _ = (va, pages); crate::paging::tlb_shootdown_kernel(); }
    #[cfg(not(target_arch = "x86_64"))]
    { crate::paging::tlb_flush_range(crate::paging::get_kernel_root(), va, pages); }
}

/// Start the kernel-mapping flush for `[va, va+pages)`; the ticket tracks this flush's own acks.
fn flush_kernel_start(va: usize, pages: usize) -> crate::paging::FlushTicket {
    #[cfg(target_arch = "x86_64")]
    { let _ = (va, pages); crate::paging::tlb_shootdown_kernel_start() }
    #[cfg(not(target_arch = "x86_64"))]
    { crate::paging::tlb_flush_range(crate::paging::get_kernel_root(), va, pages); crate::paging::FlushTicket::EMPTY }
}

fn unmap_pages(va: usize, pages: usize) {
    let root = crate::paging::get_kernel_root();
    for i in 0..pages {
        unsafe { crate::paging::unmap_page(root, va + i * PAGE); }
    }
    flush_kernel_range(va, pages);
}

/// Put a flushed range (offset, pages incl. guard) on the reuse list, merged with adjacent free ranges.
fn release_ready(list: &mut Vec<(usize, usize)>, mut off: usize, mut n: usize) {
    let mut i = 0;
    while i < list.len() {
        let (o, m) = list[i];
        if o + m * PAGE == off { off = o; n += m; list.swap_remove(i); }
        else if off + n * PAGE == o { n += m; list.swap_remove(i); }
        else { i += 1; }
    }
    list.push((off, n));
}

/// Map `pages` physical frames (each 4 KiB-aligned) contiguously.
fn map_frames(frames: &mut dyn Iterator<Item = u64>, pages: usize, mode: CacheMode) -> Option<usize> {
    if pages == 0 { return None; }
    drain(false);
    // Reserve the range under the lock, map outside it: `map_page` allocates page tables through
    // `buddy::alloc_user`, which under memory pressure drains the parked unmaps and takes `STATE`
    // (it would deadlock on itself). The range is on no list meanwhile, so nobody else gets it.
    let va = {
        let mut st = STATE.lock();
        if !st.ready { return None; }
        alloc_range(&mut st, pages)?
    };
    let root = crate::paging::get_kernel_root();
    let flags = mode.flags();
    for i in 0..pages {
        let pa = match frames.next() {
            Some(p) => p,
            None => { unmap_pages(va, i); STATE.lock().free.push((va - KVA_BASE, pages + 1)); return None; }
        };
        if !unsafe { crate::paging::map_page(root, va + i * PAGE, pa as usize & !(PAGE - 1), flags) } {
            unmap_pages(va, i);
            STATE.lock().free.push((va - KVA_BASE, pages + 1));
            return None;
        }
    }
    let mut st = STATE.lock();
    st.live.push(Region { va, pages });
    st.mapped_pages += pages;
    Some(va)
}

/// Map the physical range `[phys, phys + len)` with cache attribute `mode`
/// into the KVA window. Returns the virtual address corresponding to `phys`
/// (same offset within the page). Task context.
pub fn ioremap(phys: u64, len: usize, mode: CacheMode) -> Option<usize> {
    if len == 0 { return None; }
    let start = phys & !(PAGE as u64 - 1);
    let end = phys.checked_add(len as u64)?.checked_add(PAGE as u64 - 1)? & !(PAGE as u64 - 1);
    let pages = ((end - start) / PAGE as u64) as usize;
    let mut it = (0..pages as u64).map(|i| start + i * PAGE as u64);
    let va = map_frames(&mut it, pages, mode)?;
    Some(va + (phys - start) as usize)
}

/// Map a list of (4 KiB-aligned) physical pages into one contiguous kernel VA
/// range, in order. Task context.
pub fn vmap(pages: &[u64], mode: CacheMode) -> Option<usize> {
    let mut it = pages.iter().copied();
    map_frames(&mut it, pages.len(), mode)
}

/// Remove the mapping that contains `va` (any address inside it, e.g. what
/// `ioremap` returned). Returns false if `va` is not a live mapping.
pub fn iounmap(va: usize) -> bool { unmap_and_free(va, &[]) }

/// [`iounmap`] / [`vunmap`] for a mapping over frames the caller owns: the single place that decides when
/// those buddy blocks `(phys, order)` may be freed. The caller must NOT free them itself. If the unmap's
/// shootdown was acked by every CPU they are freed now (together with any frames parked earlier);
/// otherwise they are parked and freed after the next acked unmap, because a CPU that missed the ack may
/// still hold a stale translation of them. Returns false (nothing freed) if `va` is not a live mapping.
pub fn unmap_and_free(va: usize, frames: &[(usize, usize)]) -> bool {
    let r = {
        let mut st = STATE.lock();
        let idx = match st.live.iter().position(|r| va >= r.va && va < r.va + r.pages * PAGE) {
            Some(i) => i,
            None => return false,
        };
        st.live.swap_remove(idx)
    };
    // The range is on neither the live nor a free list now, so nobody can be handed it while the
    // shootdown wait runs outside the lock. "Acked" comes from THIS flush's own ticket.
    let root = crate::paging::get_kernel_root();
    for i in 0..r.pages { unsafe { crate::paging::unmap_page(root, r.va + i * PAGE); } }
    let mut t = flush_kernel_start(r.va, r.pages);
    let acked = !FORCE_UNACKED.load(core::sync::atomic::Ordering::Relaxed) && crate::paging::flush_wait(&mut t);
    {
        let mut st = STATE.lock();
        st.mapped_pages -= r.pages;
        if acked { release_ready(&mut st.reuse, r.va - KVA_BASE, r.pages + 1); }
        else {
            st.parked.push(Parked {
                t, ranges: alloc::vec![(r.va - KVA_BASE, r.pages + 1)],
                frames: frames.iter().map(|&(p, o)| (p, o, buddy_free as FreeFn)).collect(),
            });
            PARKED_LEN.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
        }
    }
    if acked {
        for &(p, o) in frames { buddy_free(p, o); }
        drain(false);
    }
    true
}

/// Hand over buddy blocks `(phys, order)` whose kernel mapping is gone but whose flush `t` timed out:
/// they are freed by a later [`drain`], once every CPU of the ticket has acknowledged.
pub fn park_frames(t: crate::paging::FlushTicket, frames: Vec<(usize, usize)>) {
    STATE.lock().parked.push(Parked {
        t, ranges: Vec::new(), frames: frames.into_iter().map(|(p, o)| (p, o, buddy_free as FreeFn)).collect(),
    });
    PARKED_LEN.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
}

/// Put the older `keep` entries in front of `cur` (entries pushed meanwhile) so `cur.last()` stays the newest.
pub fn restore_order<T>(mut keep: Vec<T>, cur: &mut Vec<T>) { keep.append(cur); *cur = keep; }

/// Release parked unmaps whose flush has completed. `wait`: bounded wait for the others (no lock held;
/// the buddy calls it before refusing memory). Cheap when nothing is parked.
pub fn drain(wait: bool) {
    if PARKED_LEN.load(core::sync::atomic::Ordering::Relaxed) == 0 || FORCE_UNACKED.load(core::sync::atomic::Ordering::Relaxed) { return; }
    let list = core::mem::take(&mut STATE.lock().parked);
    let mut keep = Vec::new();
    let mut done = Vec::new();
    let mut late: Vec<(usize, usize, FreeFn)> = Vec::new();
    let mut timed_out = false;
    for mut p in list {
        // After the first timeout only poll the rest: a wedged CPU must not stall every ticket.
        let ok = if HOLD_PARKED.load(core::sync::atomic::Ordering::Relaxed) { false }
            else if wait && !timed_out { crate::paging::flush_wait(&mut p.t) } else { crate::paging::flush_poll(&mut p.t) };
        if ok { done.push(p); } else { timed_out = true; keep.push(p); }
    }
    PARKED_LEN.fetch_sub(done.len(), core::sync::atomic::Ordering::Relaxed);
    {
        let mut st = STATE.lock();
        for p in &done { for &(off, n) in &p.ranges { release_ready(&mut st.reuse, off, n); } }
        // Older kept entries go BEFORE anything pushed during the drain: last_mut() must stay the newest ticket.
        restore_order(keep, &mut st.parked);
        let orph = core::mem::take(&mut st.orphans);
        match st.parked.last_mut() { Some(p) => { p.frames.extend(orph); } None => { late = orph; } }
    }
    for p in done { for &(ph, o, f) in &p.frames { f(ph, o); } }
    for &(ph, o, f) in &late { f(ph, o); }
}

/// For owners whose frames are released apart from the unmap (mapping and pages have separate
/// lifetimes): free the block with `f` now, unless an unmap is still parked behind an unacked
/// shootdown, in which case it joins the newest parked entry and is freed with it (that ticket was
/// started after every earlier unmap). Conservative: while anything is parked, blocks wait.
pub fn free_frames(phys: usize, order: usize, f: FreeFn) {
    {
        let mut st = STATE.lock();
        if let Some(p) = st.parked.last_mut() { p.frames.push((phys, order, f)); return; }
        if PARKED_LEN.load(core::sync::atomic::Ordering::Relaxed) != 0 { st.orphans.push((phys, order, f)); return; }
    }
    f(phys, order);
}

/// Same as [`iounmap`].
pub fn vunmap(va: usize) -> bool { iounmap(va) }
/// Same as [`unmap_and_free`].
pub fn vunmap_and_free(va: usize, frames: &[(usize, usize)]) -> bool { unmap_and_free(va, frames) }

/// True if `va` lies inside the KVA window.
pub fn in_window(va: usize) -> bool { va >= KVA_BASE && va < KVA_BASE + KVA_SIZE }

/// (live mappings, mapped pages, cursor bytes used).
pub fn stats() -> (usize, usize, usize) {
    let st = STATE.lock();
    (st.live.len(), st.mapped_pages, st.cursor)
}

// ── C ABI ────────────────────────────────────────────────────────────────────

/// `mode`: 0 = uncached, 1 = write-combining, 2 = write-back. NULL on failure.
#[no_mangle]
pub extern "C" fn kfacil_ioremap(phys: u64, len: usize, mode: u32) -> *mut u8 {
    ioremap(phys, len, CacheMode::from_u32(mode)).map_or(core::ptr::null_mut(), |v| v as *mut u8)
}
#[no_mangle]
pub extern "C" fn kfacil_iounmap(va: *mut u8) -> bool { iounmap(va as usize) }
/// Map `n` physical page addresses from `pages` contiguously.
#[no_mangle]
pub unsafe extern "C" fn kfacil_vmap(pages: *const u64, n: usize, mode: u32) -> *mut u8 {
    if pages.is_null() || n == 0 { return core::ptr::null_mut(); }
    let s = core::slice::from_raw_parts(pages, n);
    vmap(s, CacheMode::from_u32(mode)).map_or(core::ptr::null_mut(), |v| v as *mut u8)
}
