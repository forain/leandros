//! Virtual memory / page table management.
//!
//! Architecture-agnostic interface; arch crates provide the concrete
//! page-table walk (x86-64 4-level PT, AArch64 TTBR0/TTBR1, etc.).

extern crate alloc;
use bitflags::bitflags;

bitflags! {
    /// Page mapping flags (architecture-agnostic).
    #[derive(Clone, Copy, Debug)]
    pub struct PageFlags: u64 {
        const PRESENT   = 1 << 0;
        const WRITABLE  = 1 << 1;
        const USER      = 1 << 2;
        const EXECUTE   = 1 << 3;
        const NOCACHE   = 1 << 4;
        const MMIO      = 1 << 5;
        /// Non-cached, but still ordinary memory: unaligned access, ordinary
        /// loads and stores, no device semantics. Normal Inner/Outer
        /// Non-cacheable on AArch64 (MAIR index 2); the PCD bit on x86-64,
        /// which with the reset PAT means UC.
        ///
        /// Deliberately NOT merged with `NOCACHE`. On AArch64 `NOCACHE` selects
        /// MAIR index 3, which is Device-nGnRnE on every boot path we have —
        /// right for the framebuffer and for MMIO BARs, wrong for anything
        /// userspace memcpys through, because Device memory faults on the first
        /// unaligned access. Keeping the two apart is what lets a virtio-gpu
        /// blob be non-cached without turning the sound card's registers into
        /// speculatively-readable Normal memory.
        const WRITECOMBINE = 1 << 6;
        /// Kernel-only executable page: on AArch64 sets UXN (EL0 may never execute
        /// it) while leaving PXN clear. No effect on x86-64.
        const KERNEL_ONLY_X = 1 << 7;
        /// AArch64 FEAT_MTE: Normal Write-Back *Tagged* memory (MAIR index 4, installed by `mmu::enable_identity`
        /// when the CPU has MTE), the attribute allocation-tag instructions need. No effect on x86-64.
        const TAGGED = 1 << 8;
    }
}

extern "C" {
    fn arch_get_current_root() -> usize;
    /// Arch-provided: return the kernel page table root.
    /// On AArch64 this is TTBR1_EL1; on x86-64 it is the same as CR3.
    /// Kernel device mappings (HHDM virtual addresses) must use this root.
    fn arch_get_kernel_root() -> usize;
    /// Arch-provided: map `phys` at `virt` with the given flags in the page
    /// table rooted at `page_table_root`.  Returns `true` on success, `false`
    /// if an intermediate page-table node could not be allocated (OOM).
    /// Implemented by each arch crate and resolved at link time.
    fn arch_map_page(page_table_root: usize, virt: usize, phys: usize, flags: u64) -> bool;
    fn arch_map_run(page_table_root: usize, virt: usize, frames: *const usize, n: usize, flags: u64) -> usize;
    /// Arch-provided: remove the mapping for `virt` and flush the TLB entry.
    fn arch_unmap_page(page_table_root: usize, virt: usize);
    fn arch_unmap_range(page_table_root: usize, virt: usize, pages: usize);
    /// Arch-provided: broadcast TLB invalidation for all user-space entries to
    /// all CPUs (inner-shareable TLBI on AArch64; CR3 reload on x86-64).
    fn arch_tlb_shootdown_all();
    /// Arch-provided (x86_64): kernel-mapping shootdown, no wait; `t` records who must ack.
    #[cfg(target_arch = "x86_64")]
    fn arch_tlb_shootdown_kernel_start(t: *mut FlushTicket);
    /// Arch-provided: like `arch_tlb_shootdown_all` but no wait; `t` records who must ack.
    fn arch_tlb_shootdown_all_start(t: *mut FlushTicket);
    /// Arch-provided: invalidate `pages` pages at `va` of the address space
    /// rooted at `root` (`usize::MAX` pages: all of it) on every CPU that may
    /// cache them. x86-64: local `invlpg` + an IPI only to CPUs with `root`
    /// in CR3; AArch64: broadcast `tlbi vaae1is`.
    fn arch_tlb_flush_range(root: usize, va: usize, pages: usize);
    /// Arch-provided: invalidate one page on this CPU only.
    fn arch_tlb_flush_local_page(va: usize);
    /// Arch-provided: local flush + start of the remote flush, no waiting.
    fn arch_tlb_flush_range_start(root: usize, va: usize, pages: usize, t: *mut FlushTicket);
    /// Arch-provided: true when every CPU in the ticket has acknowledged.
    fn arch_tlb_flush_poll(t: *mut FlushTicket) -> bool;
    /// Arch-provided: bounded wait; false on timeout (do not free).
    fn arch_tlb_flush_wait(t: *mut FlushTicket) -> bool;
    /// Arch-provided: perform a flush another CPU requested of this one
    /// (x86-64; no-op on AArch64). Called from IRQ-masked spin loops.
    fn arch_tlb_service_pending();
    /// Arch-provided: raw leaf PTE for `va` in the tables rooted at `root`,
    /// or 0 when any level is absent. A block/huge leaf is returned as is.
    fn arch_leaf_pte(root: usize, va: usize) -> u64;
    fn arch_unmap_guard_page(root: usize, va: usize) -> bool;
    /// Arch-provided: map a physically contiguous run of pages; see [`map_block`].
    fn arch_map_block(root: usize, va: usize, phys: usize, pages: usize, flags: u64) -> usize;
    fn arch_tlb_shootdown_kernel();
    /// Arch-provided: free every intermediate page-table node below the user
    /// root `page_table_root` (not the root itself, never the kernel's shared
    /// nodes). Returns the number of 4 KiB table pages released.
    fn arch_free_user_page_tables(page_table_root: usize) -> usize;
    /// Arch-provided: see [`count_user_page_tables`].
    fn arch_count_user_tables(page_table_root: usize, from: usize, max: usize, next: *mut usize) -> usize;
    /// Arch-provided: unlink every user page-table node (below the root) that
    /// covers part of `[va, end)` and holds no entry at all, bottom-up, and
    /// hand each unlinked node's physical address to `sink(ctx, phys)`. The
    /// nodes are NOT freed: a CPU may still cache a walk through them until
    /// the caller has flushed `[va, end)` (see `prune_user_page_tables`).
    /// Returns the number of nodes unlinked.
    fn arch_prune_user_tables(page_table_root: usize, va: usize, end: usize,
                              sink: extern "C" fn(*mut u8, usize), ctx: *mut u8) -> usize;
    /// Arch-provided: the `i`-th user-half range the arch maps into every user
    /// root behind the VMA layer's back (AArch64: the UART/GIC identity pages
    /// `arch_alloc_page_table_root` installs). Writes `[start, end)` to
    /// `out[0..2]` and returns true, or returns false past the last one.
    fn arch_user_reserved_range(i: usize, out: *mut usize) -> bool;
}

/// Page tables taken out of an address space, to be freed after the flush. The list is in the tables' own first entries, so an
/// unmap needs no memory for it. A link is a page address: bit 0 is clear, which both architectures read as "not present"
/// (a CPU may walk through an unlinked table until the flush).
#[derive(Default)]
pub struct TableList { head: usize }

impl TableList {
    pub fn is_empty(&self) -> bool { self.head == 0 }
    pub fn count(&self) -> usize {
        let (mut n, mut at) = (0, self.head);
        // SAFETY: as in `free`; the list is ours and does not change.
        while at != 0 { n += 1; at = unsafe { (crate::phys_to_virt(at) as *const usize).read() }; }
        n
    }
    /// Free the tables. Every CPU must have flushed.
    pub fn free(mut self) {
        while self.head != 0 {
            let phys = self.head;
            // SAFETY: an unlinked table nobody else uses; its first entry is the link.
            self.head = unsafe { (crate::phys_to_virt(phys) as *const usize).read() };
            // SAFETY: as above. The other entries are empty already.
            unsafe { (crate::phys_to_virt(phys) as *mut usize).write(0); }
            crate::buddy::free(phys, 0);
        }
    }
}

extern "C" fn push_table(ctx: *mut u8, phys: usize) {
    // SAFETY: `prune_user_page_tables` passes its list; `phys` is an empty table that is no longer linked.
    unsafe {
        let l = &mut *(ctx as *mut TableList);
        (crate::phys_to_virt(phys) as *mut usize).write_volatile(l.head);
        l.head = phys;
    }
}

/// Unlink the page-table nodes left empty in `[va, end)` of the user root
/// `page_table_root`, putting them on `out`. The caller
/// must flush `[va, end)` on every CPU (`tlb_flush_range`) before freeing
/// them: a walk cache may still point into an unlinked node until then.
pub unsafe fn prune_user_page_tables(page_table_root: usize, va: usize, end: usize,
                                     out: &mut TableList) -> usize {
    if va >= end { return 0; }
    arch_prune_user_tables(page_table_root, va, end, push_table,
                           out as *mut TableList as *mut u8)
}

/// The `i`-th arch-reserved user range (see `arch_user_reserved_range`).
pub fn user_reserved_range(i: usize) -> Option<(usize, usize)> {
    let mut out = [0usize; 2];
    if unsafe { arch_user_reserved_range(i, out.as_mut_ptr()) } { Some((out[0], out[1])) } else { None }
}

/// Release the intermediate page tables of a dead user address space. Every
/// leaf must already be unmapped or about to be discarded with the root: the
/// walk frees nodes, not frames. Returns the number of table pages freed.
pub unsafe fn free_user_page_tables(page_table_root: usize) -> usize {
    arch_free_user_page_tables(page_table_root)
}

/// Page-table pages of a user address space (without the root) from address `from` on, in steps of about `max` directories of 1 GiB:
/// the count and where to go on (`usize::MAX`: finished). The caller keeps the address space from changing during the call.
pub unsafe fn count_user_page_tables(page_table_root: usize, from: usize, max: usize) -> (usize, usize) {
    let mut next = usize::MAX;
    let n = arch_count_user_tables(page_table_root, from, max, &mut next);
    (n, next)
}

/// Map a single virtual page to a physical frame in the given address space.
///
/// A user page ends below [`crate::vmm::USER_VA_END`], or this answers false
/// like a page table that could not be allocated.
pub unsafe fn map_page(
    page_table_root: usize,
    virt: usize,
    phys: usize,
    flags: PageFlags,
) -> bool {
    arch_map_page(page_table_root, virt, phys, flags.bits())
}

/// [`map_page`] for `frames.len()` consecutive pages from `virt`, walking down once per page table: absent ones, or ones that
/// keep their frame and lose rights (fork; the caller flushes afterwards). Returns how many of them, from the first on, are
/// mapped; fewer than asked: no memory for a page table.
pub unsafe fn map_run(page_table_root: usize, virt: usize, frames: &[usize], flags: PageFlags) -> usize {
    arch_map_run(page_table_root, virt, frames.as_ptr(), frames.len(), flags.bits())
}

/// [`map_page`] for `pages` consecutive pages that have no entry yet, mapped to a contiguous physical run: one walk per
/// leaf table and one barrier. Returns how many were mapped (fewer: no memory for a table).
pub unsafe fn map_block(page_table_root: usize, virt: usize, phys: usize, pages: usize, flags: PageFlags) -> usize {
    arch_map_block(page_table_root, virt, phys, pages, flags.bits())
}

/// Unmap a virtual page and flush the TLB entry on the current CPU.
pub unsafe fn unmap_page(page_table_root: usize, virt: usize) {
    arch_unmap_page(page_table_root, virt);
}

/// [`unmap_page`] for `pages` consecutive pages from `virt` (page aligned),
/// walking down to each leaf table once instead of once per page. The caller
/// flushes the range on every CPU, as after `unmap_page`.
pub unsafe fn unmap_pages(page_table_root: usize, virt: usize, pages: usize) {
    arch_unmap_range(page_table_root, virt, pages);
}

/// Punch a stack guard page out of the kernel image's mapping (the page must
/// be 4 KiB-mapped; false if it is inside a large page or unmapped already).
pub fn unmap_image_guard(va: usize) -> bool {
    unsafe { arch_unmap_guard_page(arch_get_kernel_root(), va) }
}

/// Take the leaf table (2 MiB of addresses) that covers `va` out of a kernel window mapped with 4 KiB pages only. Its physical
/// address, or `None` when there is none or it still has an entry (nothing is changed then). The caller keeps everyone from
/// mapping there, flushes every CPU, and frees the page only after that flush is confirmed: a CPU may hold the pointer to it.
pub fn unlink_leaf_table(root: usize, va: usize) -> Option<usize> {
    const M: u64 = 0x0000_FFFF_FFFF_F000;
    let mut t = crate::phys_to_virt(root) as *mut u64;
    unsafe {
        for sh in [39usize, 30] {
            let e = t.add((va >> sh) & 0x1FF).read_volatile();
            if e & 1 == 0 { return None; }
            t = crate::phys_to_virt((e & M) as usize) as *mut u64;
        }
        let slot = t.add((va >> 21) & 0x1FF);
        let e = slot.read_volatile();
        // Bit 7: a 2 MiB page (x86_64); on aarch64 the bit is not set in a table entry.
        if e & 1 == 0 || e & (1 << 7) != 0 { return None; }
        let leaf = crate::phys_to_virt((e & M) as usize) as *const u64;
        if (0..512).any(|i| leaf.add(i).read_volatile() != 0) { return None; }
        slot.write_volatile(0);
        Some((e & M) as usize)
    }
}

/// Does a kernel window mapped with 4 KiB pages have a leaf table for `va`? For statistics.
pub fn has_leaf_table(root: usize, va: usize) -> bool {
    let mut t = crate::phys_to_virt(root) as *const u64;
    for sh in [39usize, 30, 21] {
        let e = unsafe { t.add((va >> sh) & 0x1FF).read_volatile() };
        if e & 1 == 0 { return false; }
        t = crate::phys_to_virt((e & 0x0000_FFFF_FFFF_F000) as usize) as *const u64;
    }
    true
}

/// Raw leaf PTE for `va` (0 if unmapped). For diagnostics and self-tests.
pub fn leaf_pte(root: usize, va: usize) -> u64 {
    unsafe { arch_leaf_pte(root, va) }
}

/// Does the page table let a store to the present page of `va` through?
pub fn user_writable(root: usize, va: usize) -> bool {
    let e = leaf_pte(root, va);
    // x86_64: R/W. AArch64: AP[2], set = read-only.
    if cfg!(target_arch = "x86_64") { e & 2 != 0 } else { e & (1 << 7) == 0 }
}

/// Invalidate after a KERNEL mapping change: reaches every online CPU (x86_64's
/// `tlb_shootdown_all` skips CPUs on the kernel root).
pub fn tlb_shootdown_kernel() { unsafe { arch_tlb_shootdown_kernel(); } }

/// [`tlb_shootdown_kernel`] without the wait (x86_64): the ticket tracks this request's own acks, so a
/// caller decides acked/not from its OWN flush. Kernel VA or frames the flush protects must not be
/// reused until [`flush_poll`] / [`flush_wait`] says every CPU acknowledged.
#[cfg(target_arch = "x86_64")]
pub fn tlb_shootdown_kernel_start() -> FlushTicket {
    let mut t = FlushTicket::EMPTY;
    unsafe { arch_tlb_shootdown_kernel_start(&mut t); }
    t
}
/// AArch64: the broadcast TLBI is complete on return; the ticket is empty.
#[cfg(not(target_arch = "x86_64"))]
pub fn tlb_shootdown_kernel_start() -> FlushTicket { tlb_shootdown_kernel(); FlushTicket::EMPTY }

/// Invalidate all user-space TLB entries across all CPUs.
pub fn tlb_shootdown_all() {
    unsafe { arch_tlb_shootdown_all(); }
}

/// Like [`tlb_shootdown_all`] but does not wait: the returned ticket tracks this request's own
/// remote acknowledgements (see [`flush_wait`]).
pub fn tlb_shootdown_all_start() -> FlushTicket {
    let mut t = FlushTicket::EMPTY;
    unsafe { arch_tlb_shootdown_all_start(&mut t); }
    t
}

/// Invalidate `[va, va + pages * 4 KiB)` of the address space rooted at
/// `root` on every CPU that may cache it — only those (x86-64 tracks which
/// CPUs have which root loaded). Waits, bounded, for remote completion, and
/// does not say whether it came: before memory is given back, take
/// [`tlb_flush_range_start`] and its ticket.
pub fn tlb_flush_range(root: usize, va: usize, pages: usize) {
    if pages == 0 { return; }
    unsafe { arch_tlb_flush_range(root, va, pages); }
}

/// CPUs a [`FlushTicket`] has a generation for: none where a flush is complete on return, so that the ticket, which every unmap
/// makes and moves, is two words there.
const TICKET_CPUS: usize = if cfg!(target_arch = "x86_64") { 64 } else { 0 };

/// Outstanding remote part of a TLB flush (x86-64; always empty on AArch64,
/// whose broadcast TLBI is complete on return).
#[repr(C)]
pub struct FlushTicket {
    pub mask: u64,
    pub root: usize,
    /// Written for the CPUs in `mask` only: clearing 512 bytes for every unmap costs more than the flush of one thread's page.
    gens: [core::mem::MaybeUninit<u64>; TICKET_CPUS],
}

impl FlushTicket {
    pub const EMPTY: FlushTicket = FlushTicket { mask: 0, root: 0, gens: [const { core::mem::MaybeUninit::uninit() }; TICKET_CPUS] };
    #[inline]
    pub fn is_empty(&self) -> bool { self.mask == 0 }
    /// The flush generation of `cpu` when the flush was asked for. Before `cpu` goes into `mask`.
    #[inline]
    pub fn set_generation(&mut self, cpu: usize, generation: u64) { self.gens[cpu].write(generation); }
    /// # Safety
    /// `cpu` is or was in `mask` ([`FlushTicket::set_generation`] came first).
    #[inline]
    pub unsafe fn generation(&self, cpu: usize) -> u64 { unsafe { self.gens[cpu].assume_init() } }
    /// Another ticket for the CPUs still waited for.
    pub fn copy(&self) -> FlushTicket {
        let mut t = FlushTicket { mask: self.mask, root: self.root, ..FlushTicket::EMPTY };
        let mut m = self.mask;
        while m != 0 {
            let c = m.trailing_zeros() as usize;
            m &= m - 1;
            t.gens[c] = self.gens[c];
        }
        t
    }
}

/// Flush like [`tlb_flush_range`] but do not wait for remote CPUs. The pages
/// the flush protects must not be freed until [`flush_poll`] / [`flush_wait`]
/// says every CPU acknowledged.
pub fn tlb_flush_range_start(root: usize, va: usize, pages: usize) -> FlushTicket {
    let mut t = FlushTicket::EMPTY;
    if pages == 0 { return t; }
    unsafe { arch_tlb_flush_range_start(root, va, pages, &mut t); }
    t
}

/// Non-blocking: true once every CPU of the ticket acknowledged.
pub fn flush_poll(t: &mut FlushTicket) -> bool {
    if t.mask == 0 { return true; }
    unsafe { arch_tlb_flush_poll(t) }
}

/// Bounded wait. False on timeout: the caller must keep the pages alive.
pub fn flush_wait(t: &mut FlushTicket) -> bool {
    if t.mask == 0 { return true; }
    unsafe { arch_tlb_flush_wait(t) }
}

/// Invalidate every user translation of the address space rooted at `root`
/// on every CPU that may cache it.
pub fn tlb_flush_as(root: usize) {
    unsafe { arch_tlb_flush_range(root, 0, usize::MAX); }
}

/// Invalidate one page on this CPU only.
pub fn tlb_flush_local_page(va: usize) {
    unsafe { arch_tlb_flush_local_page(va); }
}

/// After an `init` probed a kernel address and unmapped it again. The other CPUs may run already, and one of them may have cached
/// it. aarch64 tells them: with `a64.asid=1` nothing else removes a kernel entry there. x86_64: this CPU only.
pub fn tlb_flush_probe(va: usize) {
    if cfg!(target_arch = "aarch64") { tlb_flush_range(get_kernel_root(), va, 1); } else { tlb_flush_local_page(va); }
}

/// Bits that switch the free shootdown acks / own-entry drain OFF (cmdline
/// `tlb.off=N`, for A/B): 1 spin relax hook, 2 copy_raw entry, 4 dispatch CR3
/// write, 8 munmap own-entry drain (back to waiting on the whole list).
pub static TLB_OFF: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);

/// Free ack from a spin relax loop (x86_64 only; see `TLB_OFF`).
#[inline]
pub fn tlb_ack_relax() {
    if TLB_OFF.load(core::sync::atomic::Ordering::Relaxed) & 1 == 0 { tlb_service_pending(); }
}

/// Free ack at user-copy entry (see `TLB_OFF`).
#[inline]
pub fn tlb_ack_copy() {
    if TLB_OFF.load(core::sync::atomic::Ordering::Relaxed) & 2 == 0 { tlb_service_pending(); }
}

/// Perform any TLB flush another CPU is waiting for on this one. Spin loops
/// that run with IRQs masked call this so a shootdown initiator is not left
/// waiting on a CPU that is waiting on it.
#[inline]
pub fn tlb_service_pending() {
    unsafe { arch_tlb_service_pending(); }
}

pub fn get_current_root() -> usize {
    unsafe { arch_get_current_root() }
}

pub fn get_kernel_root() -> usize {
    unsafe { arch_get_kernel_root() }
}

/// Map a hardware device (MMIO) into the kernel virtual address space.
pub unsafe fn map_kernel_device(phys: usize, size: usize, flags: PageFlags) -> Option<usize> {
    // Must use the kernel root (TTBR1 on AArch64, CR3 on x86-64) because
    // phys_to_virt produces HHDM addresses which live in the kernel VA range.
    let root = get_kernel_root();
    let virt = crate::phys_to_virt(phys);
    let page_phys = phys & !(crate::buddy::PAGE_SIZE - 1);
    let page_virt = virt & !(crate::buddy::PAGE_SIZE - 1);
    let pages = (size + (phys - page_phys) + crate::buddy::PAGE_SIZE - 1) / crate::buddy::PAGE_SIZE;

    for i in 0..pages {
        if !map_page(root, page_virt + i * crate::buddy::PAGE_SIZE, page_phys + i * crate::buddy::PAGE_SIZE, flags) {
            return None;
        }
    }
    Some(virt)
}

/// TLB-maintenance and CoW-promotion counters (always on: relaxed atomics).
/// Printed as a `[TLBSTAT]` delta line every 10 s by the BSP's timer tick
/// when there was activity (`sched::tlbstat_tick`).
pub mod tlbstat {
    use core::sync::atomic::{AtomicU64, Ordering::Relaxed};

    /// Cross-CPU flush requests (every shootdown call, targeted or not).
    pub static FLUSHES: AtomicU64 = AtomicU64::new(0);
    /// Flush requests that needed at least one remote CPU (x86: an IPI).
    pub static REMOTE_FLUSHES: AtomicU64 = AtomicU64::new(0);
    /// Shootdown IPIs sent (ICR writes: a shorthand broadcast or a logical-cluster
    /// multicast counts once, whatever the number of target CPUs).
    pub static IPIS: AtomicU64 = AtomicU64::new(0);
    /// Time initiators spent waiting for remote acknowledgements.
    pub static WAIT_NS: AtomicU64 = AtomicU64::new(0);
    pub static WAIT_MAX_NS: AtomicU64 = AtomicU64::new(0);
    /// Waits that gave up before every target acknowledged.
    pub static TIMEOUTS: AtomicU64 = AtomicU64::new(0);
    /// Flush requests a lock spinner serviced itself (x86).
    pub static SERVICED: AtomicU64 = AtomicU64::new(0);
    /// CoW promotions that copied the page (frame changed), with cost.
    pub static COW_COPY: AtomicU64 = AtomicU64::new(0);
    pub static COW_COPY_NS: AtomicU64 = AtomicU64::new(0);
    pub static COW_COPY_MAX_NS: AtomicU64 = AtomicU64::new(0);
    /// CoW promotions that reused the frame in place (sole owner).
    pub static COW_REUSE: AtomicU64 = AtomicU64::new(0);
    /// execve: argv/envp prefault + collection, per call.
    pub static EXEC_PRE: AtomicU64 = AtomicU64::new(0);
    pub static EXEC_PRE_NS: AtomicU64 = AtomicU64::new(0);
    pub static EXEC_PRE_MAX_NS: AtomicU64 = AtomicU64::new(0);

    extern "C" { fn arch_monotonic_ns() -> u64; }

    #[inline]
    pub fn now_ns() -> u64 { unsafe { arch_monotonic_ns() } }

    #[inline]
    pub fn add(total: &AtomicU64, max: &AtomicU64, ns: u64) {
        total.fetch_add(ns, Relaxed);
        max.fetch_max(ns, Relaxed);
    }
}
