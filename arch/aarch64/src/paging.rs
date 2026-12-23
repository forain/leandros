//! AArch64 page table management (4 KiB granule, 4-level translation).
//!
//! Implements the ARMv8-A VMSAv8-64 translation table format.
//! TTBR0_EL1 addresses user space; TTBR1_EL1 addresses the kernel.
//! We use a 48-bit VA size (256 TiB per half).

use bitflags::bitflags;

bitflags! {
    /// AArch64 stage 1 page descriptor bits.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub struct PageDescFlags: u64 {
        /// Entry is valid.
        const VALID     = 1 << 0;
        /// Entry is a table (L0-L2) or page (L3).  Must be 1 for L3 entries.
        const TABLE     = 1 << 1;
        /// Memory attributes index (MAIR_EL1).
        const ATTR_NORM    = 0 << 2; // index 0 (normal WB/WA)
        const ATTR_DEV     = 1 << 2; // index 1 (measured: MAIR_EL1 attribute 1 is 0x00 = Device-nGnRnE, not Device-nGnRE — see the ATTR_NOCACHE doc below)
        /// Index 2 — Normal memory, Inner and Outer Non-cacheable (attribute
        /// 0x44). The one MAIR attribute this kernel programs for itself, in
        /// `mmu::enable_identity`; claiming index 2 is safe precisely because
        /// the slot it replaces (the old `ATTR_STRICT`) had no users at all.
        const ATTR_NORMAL_NC = 2 << 2;
        /// Index 3. Named for what it was believed to be, kept for what it
        /// actually is: `arch/aarch64/src/lib.rs:84`'s runtime `MAIR_EL1`
        /// read shows Limine hands the kernel a flat `0x00000000000000ff` —
        /// attribute 0 is 0xFF (Normal WB/WA) and attributes 1..7 are all
        /// zero. An undefined attribute byte of 0x00 is Device-nGnRnE, so
        /// both ATTR_NOCACHE (index 3) and ATTR_DEV (index 1, above) select
        /// Device-nGnRnE, not Normal-NC and not Device-nGnRE respectively.
        /// `mmu::enable_identity` installs the only attribute this kernel
        /// actually defines, index 2 = 0x44 (Normal Inner/Outer Non-cacheable),
        /// via a read-modify-write over this same flat MAIR_EL1 before
        /// `arch::init` maps anything. Use ATTR_NORMAL_NC for anything that
        /// needs non-cached *Normal* memory.
        ///
        /// The framebuffer used to be mapped with this and was therefore Device
        /// memory, which is correct-but-ruinous for a surface whose cost is bulk
        /// pixel movement — Device-nGnRnE forbids the CPU from merging even two
        /// adjacent pixel stores. It is ATTR_NORMAL_NC now; see `lib.rs`'s
        /// framebuffer mapping. Nothing else selects index 3 any more, so this
        /// constant is retained for the MAIR archaeology above rather than for
        /// any caller.
        const ATTR_NOCACHE = 3 << 2;
        /// Index 4 — Normal Write-Back Tagged (attribute 0xf0), installed by `mmu::enable_identity` on a CPU with MTE.
        const ATTR_TAGGED = 4 << 2;
        /// Non-secure access.
        const NS        = 1 << 5;
        /// User (EL0) access allowed.
        const USER      = 1 << 6;
        /// Read-only access (for both EL0 and EL1).
        const RDONLY    = 1 << 7;
        /// Shareability: Inner Shareable.
        const INNER_SHR = 3 << 8;
        /// Access Flag: set to 1 to avoid access faults.
        const AF        = 1 << 10;
        /// Privileged Execute-Never (stage 1, EL1&0 regime: bit 53).
        const PXN       = 1u64 << 53;
        /// Unprivileged Execute-Never (bit 54; was swapped with PXN until
        /// 2026-10-20, harmless while nothing set either one alone).
        const UXN       = 1u64 << 54;
        /// Helper for NO_EXEC (sets both UXN and PXN).
        const NO_EXEC   = (1u64 << 53) | (1u64 << 54);
    }
}

// ── Low-level Page Table Walker ──────────────────────────────────────────────

/// Map a range of 4 KiB pages into the specified PGD.
pub unsafe fn map_range(pgd_phys: *mut u64, virt: usize, phys: usize, size: usize, flags: PageDescFlags) -> bool {
    let num_pages = (size + 4095) / 4096;
    for i in 0..num_pages {
        let offset = i * 4096;
        if !map_4k(pgd_phys, virt + offset, phys + offset, flags) {
            return false;
        }
    }
    true
}

/// Map a single 4 KiB page into the specified PGD.
///
/// # Safety
/// `pgd_phys` must point to a valid Level-0 page table.
///
/// False also for a user page outside the user half: the table indexes below
/// keep only 48 bits of the address.
pub unsafe fn map_4k(pgd_phys: *mut u64, virt: usize, phys: usize, flags: PageDescFlags) -> bool {
    if virt >= mm::vmm::USER_VA_END && flags.contains(PageDescFlags::USER) { return false; }
    let l3 = (virt >> 12) & 0x1FF;
    let p3 = match leaf_table(pgd_phys, virt) {
        Ensure::Table(p) => mm::phys_to_virt(p as usize) as *mut u64,
        Ensure::Block    => return true,  // already mapped by a larger block
        Ensure::Oom      => return false,
    };

    // L3 entry: page descriptor (bit 1 = 1, bit 0 = 1).
    let final_entry = phys as u64 | flags.bits() | 0b11;
    p3.add(l3).write(final_entry);

    // Publish the new leaf descriptor before any subsequent translation can
    // observe a stale (invalid) entry.  This matters for demand paging: the
    // EL0 fault handler maps a page and `eret`s straight back to the faulting
    // instruction, whose re-walk runs immediately on the same PE.  An
    // invalid→valid transition needs no TLBI (the architecture never caches
    // faulting entries), so a store barrier is sufficient.
    core::arch::asm!("dsb ishst", "isb", options(nostack, preserves_flags));

    true
}

/// The table that holds the 4 KiB descriptor of `virt`, made if absent.
#[inline(always)]
unsafe fn leaf_table(pgd_phys: *mut u64, virt: usize) -> Ensure {
    let mut t = mm::phys_to_virt(pgd_phys as usize) as *mut u64;
    let user = virt < mm::vmm::USER_VA_END;
    for sh in [39usize, 30] {
        t = match ensure_table(t, (virt >> sh) & 0x1FF, user) {
            Ensure::Table(p) => mm::phys_to_virt(p as usize) as *mut u64,
            other => return other,
        };
    }
    ensure_table(t, (virt >> 21) & 0x1FF, user)
}

/// Unmap a single 4 KiB page and invalidate its TLB entry.
///
/// # Safety
/// `pgd` must point to a valid PGD and `virt` must be 4-KiB aligned.
pub unsafe fn unmap_4k(pgd_phys: *mut u64, virt: usize) {
    let pgd = mm::phys_to_virt(pgd_phys as usize) as *mut u64;
    let l0 = (virt >> 39) & 0x1FF;
    let l1 = (virt >> 30) & 0x1FF;
    let l2 = (virt >> 21) & 0x1FF;
    let l3 = (virt >> 12) & 0x1FF;

    let e0 = pgd.add(l0).read();
    if e0 & PageDescFlags::VALID.bits() == 0 { return; }
    let p1 = mm::phys_to_virt((e0 & 0x0000_FFFF_FFFF_F000) as usize) as *mut u64;

    let e1 = p1.add(l1).read();
    if e1 & PageDescFlags::VALID.bits() == 0 { return; }
    let p2 = mm::phys_to_virt((e1 & 0x0000_FFFF_FFFF_F000) as usize) as *mut u64;

    let e2 = p2.add(l2).read();
    if e2 & PageDescFlags::VALID.bits() == 0 { return; }
    let p3 = mm::phys_to_virt((e2 & 0x0000_FFFF_FFFF_F000) as usize) as *mut u64;

    p3.add(l3).write(0);
}

/// Outcome of resolving an intermediate page-table level.
enum Ensure {
    /// The next-level table (physical pointer).
    Table(*mut u64),
    /// A valid block descriptor already maps this region. Callers mapping HHDM
    /// device ranges treat this as success: the block is an identity-offset
    /// mapping, so the target VA already resolves to the intended physical page.
    Block,
    /// Could not allocate an intermediate table (out of memory).
    Oom,
}

/// Resolve `parent[idx]` to its next-level table, allocating one if absent.
/// `user`: a table of a process, charged to its cgroup.
unsafe fn ensure_table(parent: *mut u64, idx: usize, user: bool) -> Ensure {
    use core::sync::atomic::{AtomicU64, Ordering};
    let slot = AtomicU64::from_ptr(parent.add(idx));
    let mut new_phys: Option<usize> = None;
    loop {
        let entry = slot.load(Ordering::Acquire);
        if entry & PageDescFlags::VALID.bits() != 0 {
            if let Some(p) = new_phys {
                // Lost the install race: release our unused table.
                mm::buddy::free(p, 0);
            }
            // Bit 1 is 1 for a table (L0-L2) or page (L3); 0 marks a block.
            if entry & 0b10 == 0 {
                return Ensure::Block;
            }
            return Ensure::Table((entry & 0x0000_FFFF_FFFF_F000) as *mut u64);
        }
        let table_phys = match new_phys {
            Some(p) => p,
            None => {
                let p = match mm::memcg::alloc_table(user) {
                    Some(p) => p,
                    None => return Ensure::Oom,
                };
                (mm::phys_to_virt(p) as *mut u8).write_bytes(0, mm::buddy::PAGE_SIZE);
                new_phys = Some(p);
                p
            }
        };
        let new = table_phys as u64 | PageDescFlags::TABLE.bits() | PageDescFlags::VALID.bits();
        if slot.compare_exchange(entry, new, Ordering::AcqRel, Ordering::Acquire).is_ok() {
            return Ensure::Table(table_phys as *mut u64);
        }
    }
}

// ── arch_map_page / arch_unmap_page ──────────────────────────────────────────

/// Broadcast a TLB invalidation for all user-space entries to all CPUs.
///
/// # SMP correctness requirement
///
/// `arch_set_page_table` only writes TTBR0_EL1 on the **current** CPU.  When a
/// thread's mappings are changed on CPU A, `tlb_shootdown_all` must be called to
/// ensure CPU B sees the changes.
#[no_mangle]
pub unsafe extern "C" fn arch_tlb_shootdown_kernel() { arch_tlb_shootdown_all() }

#[no_mangle]
pub unsafe extern "C" fn arch_tlb_shootdown_all() {
    mm::paging::tlbstat::FLUSHES.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
    core::arch::asm!(
        "dsb ishst",
        "tlbi vmalle1is",   // broadcast across inner-shareable domain
        "dsb ish",
        "isb",
        options(nostack)
    );
}

/// Broadcast TLBI is complete on return: the ticket is always empty.
#[no_mangle]
pub unsafe extern "C" fn arch_tlb_shootdown_all_start(t: *mut mm::paging::FlushTicket) {
    arch_tlb_shootdown_all();
    (*t).mask = 0;
}

/// Pages up to which a range flush issues one `tlbi vaae1is` per page;
/// above it a single `tlbi vmalle1is` is cheaper (notably under TCG, where
/// every broadcast TLBI synchronises all vCPUs).
const RANGE_TLBI_MAX: usize = 16;

/// Invalidate `pages` pages at `va` (`usize::MAX`: everything) on every PE.
///
/// No IPI is involved: `TLBI …IS` is broadcast to the inner-shareable domain
/// by hardware and the trailing `dsb ish` waits for every PE to complete it.
/// There are no ASIDs (each TTBR0 switch does a local `tlbi vmalle1`), user
/// entries are global, so the by-VA form is the all-ASID one and `root` is
/// not needed to scope it.
#[no_mangle]
pub unsafe extern "C" fn arch_tlb_flush_range(_root: usize, va: usize, pages: usize) {
    mm::paging::tlbstat::FLUSHES.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
    if pages > RANGE_TLBI_MAX {
        core::arch::asm!("dsb ishst", "tlbi vmalle1is", "dsb ish", "isb", options(nostack));
        return;
    }
    core::arch::asm!("dsb ishst", options(nostack));
    for i in 0..pages {
        let arg = ((va + i * 4096) >> 12) & 0x0000_0FFF_FFFF_FFFF;
        core::arch::asm!("tlbi vaae1is, {a}", a = in(reg) arg, options(nostack));
    }
    core::arch::asm!("dsb ish", "isb", options(nostack));
}

/// Invalidate one page on this PE only: a permission upgrade (read-only →
/// writable, same frame) needs no break-before-make, but a PE may keep the
/// read-only entry that just faulted, and re-fault on it.
#[no_mangle]
pub unsafe extern "C" fn arch_tlb_flush_local_page(va: usize) {
    let arg = (va >> 12) & 0x0000_0FFF_FFFF_FFFF;
    core::arch::asm!("dsb nshst", "tlbi vaale1, {a}", "dsb nsh", "isb", a = in(reg) arg, options(nostack));
}

/// No TLB work to service (broadcast TLBI), but every masked cross-CPU wait
/// loop calls this, so it doubles as the kexec park point.
#[no_mangle]
pub extern "C" fn arch_tlb_service_pending() { sched::wedge::park_check(); }

/// Broadcast TLBI is complete on return: the ticket is always empty.
#[no_mangle]
pub unsafe extern "C" fn arch_tlb_flush_range_start(
    root: usize, va: usize, pages: usize, t: *mut mm::paging::FlushTicket)
{
    arch_tlb_flush_range(root, va, pages);
    (*t).mask = 0;
}

#[no_mangle]
pub unsafe extern "C" fn arch_tlb_flush_poll(_t: *mut mm::paging::FlushTicket) -> bool { true }

#[no_mangle]
pub unsafe extern "C" fn arch_tlb_flush_wait(_t: *mut mm::paging::FlushTicket) -> bool { true }

/// Translate mm::PageFlags bits to AArch64 page-descriptor flags.
fn translate_flags(bits: u64) -> PageDescFlags {
    use mm::paging::PageFlags;
    let src = PageFlags::from_bits_truncate(bits);
    // Always-required bits for a valid page descriptor with access flag.
    let mut f = PageDescFlags::VALID | PageDescFlags::AF | PageDescFlags::INNER_SHR;
    // EL0 pages are never executable at EL1 (PXN), whatever their EL0
    // permissions: the kernel must not be steerable into user-supplied code.
    // (A page EL0 can write is implicitly PXN already; this covers the
    // read-only executable ones: every text segment and JIT code page.)
    if src.contains(PageFlags::USER)     { f |= PageDescFlags::USER | PageDescFlags::PXN; }
    if !src.contains(PageFlags::WRITABLE){ f |= PageDescFlags::RDONLY; }
    if !src.contains(PageFlags::EXECUTE) { f |= PageDescFlags::NO_EXEC; }
    if src.contains(PageFlags::KERNEL_ONLY_X) { f |= PageDescFlags::UXN; }
    if src.contains(PageFlags::MMIO)     { f |= PageDescFlags::ATTR_DEV; }     // MAIR index 1
    else if src.contains(PageFlags::NOCACHE) { f |= PageDescFlags::ATTR_NOCACHE; } // MAIR index 3
    // Non-cached but still Normal: unaligned access and plain memcpy are legal,
    // which Device-nGnRnE (index 3, above) does not allow. This is arm64's
    // write-combining mapping; the attribute is installed by
    // `mmu::enable_identity` before anything can use it.
    else if src.contains(PageFlags::WRITECOMBINE) { f |= PageDescFlags::ATTR_NORMAL_NC; } // MAIR index 2
    else if src.contains(PageFlags::TAGGED) { f |= PageDescFlags::ATTR_TAGGED; } // MAIR index 4 (MTE only)

    f
}

#[no_mangle]
pub unsafe extern "C" fn arch_map_page(
    page_table_root: usize,
    virt: usize,
    phys: usize,
    flags: u64,
) -> bool {
    map_4k(page_table_root as *mut u64, virt, phys, translate_flags(flags))
}

/// `arch_map_page` for `n` consecutive pages from `virt` with the frames `frames[..n]`: one walk per page table and one
/// barrier at the end (nobody can have used a page before the caller returns to user space; see `map_4k` for why no TLBI).
/// Returns how many were mapped (fewer: no memory for a table).
#[no_mangle]
pub unsafe extern "C" fn arch_map_run(page_table_root: usize, virt: usize, frames: *const usize, n: usize, flags: u64) -> usize {
    let bits = translate_flags(flags).bits() | 0b11;
    let mut done = 0usize;
    while done < n {
        let va = virt + (done << 12);
        let first = (va >> 12) & 0x1FF;
        let take = (512 - first).min(n - done);
        match leaf_table(page_table_root as *mut u64, va) {
            Ensure::Table(p) => {
                let pt = mm::phys_to_virt(p as usize) as *mut u64;
                for i in 0..take { pt.add(first + i).write_volatile(*frames.add(done + i) as u64 | bits); }
            }
            Ensure::Block => {} // already mapped by a larger block
            Ensure::Oom => break,
        }
        done += take;
    }
    core::arch::asm!("dsb ishst", "isb", options(nostack, preserves_flags));
    done
}

/// Stack guard pages inside the kernel image (`.bss` stacks): clear the 4 KiB
/// leaf of `va` and broadcast-invalidate it. False, and nothing changed, if
/// the page is not mapped by a genuine 4 KiB descriptor (a block cannot be
/// punched without break-before-make on a live mapping).
#[no_mangle]
pub unsafe extern "C" fn arch_unmap_guard_page(root: usize, va: usize) -> bool {
    let mut t = mm::phys_to_virt(root) as *mut u64;
    for (lvl, sh) in [39usize, 30, 21, 12].into_iter().enumerate() {
        let ix = (va >> sh) & 0x1FF;
        let e = t.add(ix).read();
        if e & 1 == 0 { return false; }
        if lvl == 3 {
            t.add(ix).write(0);
            core::arch::asm!("dsb ishst", "tlbi vaae1is, {a}", "dsb ish", "isb",
                a = in(reg) (va >> 12) as u64, options(nostack));
            return true;
        }
        if lvl > 0 && e & 0b10 == 0 { return false; } // block descriptor
        t = mm::phys_to_virt((e & 0x0000_FFFF_FFFF_F000) as usize) as *mut u64;
    }
    false
}

/// Map `pages` pages from `virt` to the physical run from `phys`; the entries are not valid yet. One walk per leaf table
/// (2 MiB) and one barrier for all, where `arch_map_page` pays for both on every page. Returns the pages mapped, fewer
/// only when a table could not be allocated.
#[no_mangle]
pub unsafe extern "C" fn arch_map_block(page_table_root: usize, virt: usize, phys: usize, pages: usize, flags: u64) -> usize {
    let bits = translate_flags(flags).bits() | 0b11;
    let mut done = 0;
    while done < pages {
        let va = virt + (done << 12);
        let first = (va >> 12) & 0x1FF;
        let n = (512 - first).min(pages - done);
        match leaf_table(page_table_root as *mut u64, va) {
            Ensure::Table(p) => {
                let t = mm::phys_to_virt(p as usize) as *mut u64;
                // Volatile: one 8-byte store per entry, the hardware walker may read it.
                for i in 0..n { t.add(first + i).write_volatile((phys + ((done + i) << 12)) as u64 | bits); }
            }
            Ensure::Block => {} // mapped by a larger block, as in map_4k
            Ensure::Oom => break,
        }
        done += n;
    }
    // See map_4k: publishes the entries to this CPU's next walk.
    core::arch::asm!("dsb ishst", "isb", options(nostack, preserves_flags));
    done
}

#[no_mangle]
pub unsafe extern "C" fn arch_unmap_page(page_table_root: usize, virt: usize) {
    unmap_4k(page_table_root as *mut u64, virt);
}

#[no_mangle]
pub unsafe extern "C" fn arch_unmap_range(page_table_root: usize, virt: usize, pages: usize) {
    let mut va = virt;
    let mut left = pages;
    while left > 0 {
        // Pages up to the end of this leaf table (2 MiB).
        let first = (va >> 12) & 0x1FF;
        let n = (512 - first).min(left);
        let mut t = mm::phys_to_virt(page_table_root) as *mut u64;
        let mut present = true;
        for sh in [39usize, 30, 21] {
            let e = t.add((va >> sh) & 0x1FF).read();
            if e & PageDescFlags::VALID.bits() == 0 { present = false; break; }
            t = mm::phys_to_virt((e & 0x0000_FFFF_FFFF_F000) as usize) as *mut u64;
        }
        if present {
            for i in 0..n {
                // Volatile: one 8-byte store per entry, the hardware walker may read it.
                t.add(first + i).write_volatile(0);
            }
        }
        va += n << 12;
        left -= n;
    }
}

// ── arch_set_page_table ───────────────────────────────────────────────────────

/// Returns the current user-space page table root (TTBR0_EL1).
///
/// Used by the scheduler and process management to track the active user
/// address space.  Kernel code lives in TTBR1_EL1 — see `arch_get_kernel_root`.
#[no_mangle]
pub unsafe extern "C" fn arch_get_current_root() -> usize {
    let ttbr0: u64;
    core::arch::asm!("mrs {}, ttbr0_el1", out(reg) ttbr0);
    (ttbr0 & 0x0000_FFFF_FFFF_F000) as usize
}

/// Returns the kernel page table root (TTBR1_EL1).
///
/// On AArch64 the kernel address space lives in TTBR1.  Kernel device
/// mappings (HHDM addresses, 0xFFFF…) must be inserted here, not in TTBR0.
/// This is distinct from `arch_get_current_root` which tracks the user space.
#[no_mangle]
pub unsafe extern "C" fn arch_get_kernel_root() -> usize {
    let ttbr1: u64;
    core::arch::asm!("mrs {}, ttbr1_el1", out(reg) ttbr1);
    (ttbr1 & 0x0000_FFFF_FFFF_F000) as usize
}

#[no_mangle]
pub unsafe extern "C" fn arch_set_page_table(root: usize) {
    core::arch::asm!(
        "msr ttbr0_el1, {r}",
        "isb",
        "tlbi vmalle1",
        "dsb nsh",
        "isb",
        r = in(reg) root as u64,
        options(nostack)
    );
}

/// Detach this CPU from any task page table — no-op on AArch64.
///
/// The kernel runs from TTBR1, which never changes; a stale TTBR0 is only
/// walked if kernel code touches user VAs outside a task's own context,
/// which legitimate paths (software walks via the HHDM, as
/// `sched::copy_to_task` does for another process) never do.  Unlike x86-64 there is also no
/// IPI handler that reloads the root behind our back — TLB maintenance is
/// hardware-broadcast (`tlbi …is`).  Clearing TTBR0 here is therefore not
/// needed.
#[no_mangle]
pub unsafe extern "C" fn arch_load_kernel_page_table() {
}

// ── arch_free_user_page_tables ───────────────────────────────────────────────

/// Free every intermediate table reachable from the TTBR0 root `pgd_phys`
/// (L1, L2 and L3 tables), returning how many 4 KiB table pages were
/// released. The root itself is left to the caller.
///
/// A TTBR0 root is private to one address space: `arch_alloc_page_table_root`
/// starts from a zeroed page and every table below it — including the ones
/// behind the UART/GIC identity mappings it installs — was allocated for this
/// root alone, so the whole tree is ours to return. TTBR1 (the kernel half)
/// is a separate root and is never reachable from here. Block descriptors
/// (bit 1 clear) are leaves and are skipped; leaf page frames belong to the
/// VMA layer and are not touched.
#[no_mangle]
pub unsafe extern "C" fn arch_free_user_page_tables(pgd_phys: usize) -> usize {
    const ADDR: u64 = 0x0000_FFFF_FFFF_F000;
    let valid = PageDescFlags::VALID.bits();
    let mut freed = 0usize;
    let pgd = mm::phys_to_virt(pgd_phys) as *mut u64;
    for i in 0..512 {
        let e0 = pgd.add(i).read();
        if e0 & valid == 0 || e0 & 0b10 == 0 { continue; }
        let l1_phys = (e0 & ADDR) as usize;
        let l1 = mm::phys_to_virt(l1_phys) as *mut u64;
        for j in 0..512 {
            let e1 = l1.add(j).read();
            if e1 & valid == 0 || e1 & 0b10 == 0 { continue; }
            let l2_phys = (e1 & ADDR) as usize;
            let l2 = mm::phys_to_virt(l2_phys) as *mut u64;
            for k in 0..512 {
                let e2 = l2.add(k).read();
                if e2 & valid == 0 || e2 & 0b10 == 0 { continue; }
                mm::buddy::free((e2 & ADDR) as usize, 0);
                freed += 1;
            }
            mm::buddy::free(l2_phys, 0);
            freed += 1;
            mm::vmm::teardown_tables_point();
        }
        mm::buddy::free(l1_phys, 0);
        freed += 1;
        pgd.add(i).write(0);
    }
    freed
}

/// Count the page-table pages below the user root, from address `from` on, looking into about `max` directories in one call. `*next`:
/// where to go on, `usize::MAX` after the last one.
#[no_mangle]
pub unsafe extern "C" fn arch_count_user_tables(pgd_phys: usize, from: usize, max: usize, next: *mut usize) -> usize {
    const ADDR: u64 = 0x0000_FFFF_FFFF_F000;
    let is_table = |e: u64| e & PageDescFlags::VALID.bits() != 0 && e & 0b10 != 0;
    let (mut n, mut seen) = (0usize, 0usize);
    let t0 = mm::phys_to_virt(pgd_phys) as *const u64;
    for i in (from >> 39)..512 {
        let e0 = t0.add(i).read();
        if !is_table(e0) { continue; }
        let t1 = mm::phys_to_virt((e0 & ADDR) as usize) as *const u64;
        let j0 = if i == from >> 39 { (from >> 30) & 511 } else { 0 };
        if j0 == 0 { n += 1; }
        for j in j0..512 {
            let e1 = t1.add(j).read();
            if !is_table(e1) { continue; }
            if seen == max { *next = i << 39 | j << 30; return n - (j == 0) as usize; }
            seen += 1;
            let t2 = mm::phys_to_virt((e1 & ADDR) as usize) as *const u64;
            n += 1 + (0..512).filter(|&k| is_table(t2.add(k).read())).count();
        }
    }
    *next = usize::MAX;
    n
}

// ── arch_prune_user_tables ───────────────────────────────────────────────────

/// True if the 512-entry table at HHDM pointer `t` holds no descriptor at all.
unsafe fn table_is_empty(t: *const u64) -> bool {
    (0..512).all(|i| t.add(i).read() == 0)
}

/// Unlink every L3, L2 and L1 table below the TTBR0 root `pgd_phys` that
/// covers part of `[va, end)` and is empty, bottom-up, passing each unlinked
/// table to `sink`. The UART/GIC identity pages `arch_alloc_page_table_root`
/// installs keep their tables non-empty, so they are never unlinked. Block
/// descriptors are leaves and are skipped. Nothing is freed here: the caller
/// flushes `[va, end)` first (`tlbi vaae1is` invalidates walk-cache entries
/// at every level for the VA; above 16 pages it is a `vmalle1is`).
#[no_mangle]
pub unsafe extern "C" fn arch_prune_user_tables(
    pgd_phys: usize, va: usize, end: usize,
    sink: extern "C" fn(*mut u8, usize), ctx: *mut u8,
) -> usize {
    const ADDR: u64 = 0x0000_FFFF_FFFF_F000;
    const USER_TOP: usize = 1 << 48;
    let end = end.min(USER_TOP);
    if va >= end { return 0; }
    let last = end - 1;
    let valid = PageDescFlags::VALID.bits();
    let is_table = |e: u64| e & valid != 0 && e & 0b10 != 0;
    let mut n = 0usize;
    let pgd = mm::phys_to_virt(pgd_phys) as *mut u64;
    for i in (va >> 39)..=(last >> 39) {
        let e0 = pgd.add(i).read();
        if !is_table(e0) { continue; }
        let l1_phys = (e0 & ADDR) as usize;
        let l1 = mm::phys_to_virt(l1_phys) as *mut u64;
        let b0 = i << 39;
        let (lo0, hi0) = (va.max(b0), last.min(b0 + (1 << 39) - 1));
        for j in ((lo0 >> 30) & 511)..=((hi0 >> 30) & 511) {
            let e1 = l1.add(j).read();
            if !is_table(e1) { continue; }
            let l2_phys = (e1 & ADDR) as usize;
            let l2 = mm::phys_to_virt(l2_phys) as *mut u64;
            let b1 = b0 + (j << 30);
            let (lo1, hi1) = (lo0.max(b1), hi0.min(b1 + (1 << 30) - 1));
            for k in ((lo1 >> 21) & 511)..=((hi1 >> 21) & 511) {
                let e2 = l2.add(k).read();
                if !is_table(e2) { continue; }
                let l3_phys = (e2 & ADDR) as usize;
                if table_is_empty(mm::phys_to_virt(l3_phys) as *const u64) {
                    l2.add(k).write(0);
                    sink(ctx, l3_phys);
                    n += 1;
                }
            }
            if table_is_empty(l2) {
                l1.add(j).write(0);
                sink(ctx, l2_phys);
                n += 1;
            }
        }
        if table_is_empty(l1) {
            pgd.add(i).write(0);
            sink(ctx, l1_phys);
            n += 1;
        }
    }
    n
}

/// No range of a user address space is reserved by the architecture: the
/// TTBR0 roots carry no device identity pages any more (see
/// `arch_alloc_page_table_root`).
#[no_mangle]
pub unsafe extern "C" fn arch_user_reserved_range(_i: usize, _out: *mut usize) -> bool { false }

// ── arch_alloc_page_table_root ────────────────────────────────────────────────

/// Allocate a new page-table root (Level 0) for a user address space.
///
/// Returns the physical address of the page, or 0 on OOM.
/// Called by `sched::spawn_user` via an `extern "C"` declaration.
#[no_mangle]
pub unsafe extern "C" fn arch_alloc_page_table_root() -> usize {
    match mm::memcg::alloc_table(true) {
        Some(phys) => {
            let virt = mm::phys_to_virt(phys) as *mut u8;
            virt.write_bytes(0, mm::buddy::PAGE_SIZE);

            // No device identity pages: the kernel reaches the UART and the
            // GIC through the HHDM alias in TTBR1. An identity page at the
            // QEMU virt UART/GICD/GICC addresses (0x09000000, 0x08000000,
            // 0x08010000) used to sit here; being present (kernel-only) in
            // every root, it silently shadowed a user mapping of the same
            // address, so a >128 MiB static image whose text covers
            // 0x8010000 (MAME at lld's default base) took a permission fault
            // there forever (lane execfault).

            phys
        }
        None => 0,
    }
}

/// Raw leaf descriptor for `va` (0 if any level is invalid; blocks returned as is).
#[no_mangle]
pub unsafe extern "C" fn arch_leaf_pte(root: usize, va: usize) -> u64 {
    const V: u64 = 1;
    const TBL: u64 = 2;
    const M: u64 = 0x0000_FFFF_FFFF_F000;
    let mut t = mm::phys_to_virt(root) as *const u64;
    for (lvl, sh) in [39usize, 30, 21, 12].into_iter().enumerate() {
        let e = t.add((va >> sh) & 0x1FF).read();
        if e & V == 0 { return 0; }
        if lvl == 3 || e & TBL == 0 { return e; }
        t = mm::phys_to_virt((e & M) as usize) as *const u64;
    }
    0
}
