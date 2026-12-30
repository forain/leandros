//! x86-64 four-level page table (PML4 → PDPT → PD → PT, 4 KiB pages).
//!
//! Implements the IA-32e paging structures described in Intel SDM Vol 3A §4.5.

use bitflags::bitflags;

bitflags! {
    #[derive(Clone, Copy)]
    pub struct PageTableFlags: u64 {
        const PRESENT       = 1 << 0;
        const WRITABLE      = 1 << 1;
        const USER          = 1 << 2;
        const WRITE_THROUGH = 1 << 3;
        const NO_CACHE      = 1 << 4;
        const ACCESSED      = 1 << 5;
        const DIRTY         = 1 << 6;
        const HUGE          = 1 << 7;
        /// Bit 7 again, under the name it has in a **leaf 4 KiB PTE**: the PAT
        /// bit, the high bit of the 3-bit index (PAT:PCD:PWT) into IA32_PAT.
        ///
        /// It is the same bit as `HUGE` because the two never coexist: bit 7 is
        /// PS in a PDPTE/PDE and PAT in a PT entry, and this kernel writes leaf
        /// entries only at the PT level (`map_4k` is the only function that
        /// writes a mapping, and `ensure_table` masks intermediate entries down
        /// to PRESENT|WRITABLE|USER before storing them, so this bit can never
        /// reach a level where it would mean "huge page"). On a 2 MiB PDE the
        /// PAT bit is bit **12**, not bit 7 — if a 2 MiB mapping path is ever
        /// added it needs its own constant, not this one.
        const PAT_4K        = 1 << 7;
        const NO_EXECUTE    = 1 << 63;
    }
}

// ── IA32_PAT (MSR 0x277) ──────────────────────────────────────────────────────

/// Page Attribute Table MSR.
#[cfg(target_arch = "x86_64")]
const IA32_PAT: u32 = 0x277;

/// PAT entry encodings (SDM Vol 3A, Table 11-10).
#[cfg(target_arch = "x86_64")]
const PAT_TYPE_WC: u64 = 0x01;

/// Which IA32_PAT entry this kernel guarantees is Write Combining.
///
/// PA5 is selected by a leaf PTE with PAT=1, PCD=0, PWT=1 (index 0b101).
///
/// The choice is not arbitrary and not merely "an unused slot" — it is the slot
/// for which the write is provably harmless on *both* of our boot paths:
///
///   * Under Limine 11.4.1, PA5 is **already** WC. Both of the bootloader's
///     `wrmsr 0x277` sites (one guarded by `test edx, 0x10000`, the CPUID.01H
///     PAT feature bit) write EDX:EAX = 0x00000105:0x00070406, i.e.
///     PA0=WB PA1=WT PA2=UC- PA3=UC PA4=WP PA5=WC PA6=UC PA7=UC. Writing WC to
///     PA5 there is a value-identical store: it cannot reinterpret a single
///     existing translation, including whichever of Limine's own mappings set
///     the PAT bit to get WC (the framebuffer).
///
///   * Under our direct-boot path (`kernel/src/entry_x86_64.s`), which writes
///     only EFER and never touches IA32_PAT, the reset PAT applies and PA5 is
///     WT. There the write does change the slot — but nothing can be selecting
///     it: a PTE only reaches PA4..PA7 by setting the PAT bit, and setting that
///     bit without having programmed IA32_PAT is exactly what Limine's CPUID
///     guard exists to avoid. Our own mappings have never set it (this constant
///     is its first user), and the direct-boot page tables are 2 MiB PDEs whose
///     PAT bit (bit 12) is clear.
///
/// So on the loader path the value is unchanged, and on the direct-boot path
/// the slot has no users. Both branches leave every live translation meaning
/// exactly what it meant before.
#[cfg(target_arch = "x86_64")]
const PAT_IDX_WC: u32 = 5;

/// IA32_PAT as the BSP left it, for every AP to adopt verbatim.
///
/// The *inherited* value is not kept in a static, only printed: it is the
/// evidence for everything `PAT_IDX_WC` claims — and the one thing static
/// analysis of a binary bootloader cannot settle on its own — but nothing in
/// the kernel consumes it, and a static no code reads is a static the optimiser
/// is free to stop writing. Expect `before=0x0000010500070406
/// after=0x0000010500070406` on the Limine path (unchanged, as argued above)
/// and `before=0x0007040600070406 after=0x0007010600070406` on direct boot.
#[cfg(target_arch = "x86_64")]
pub static PAT_AFTER: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);

/// Set once the BSP has installed and read back a PAT with WC at `PAT_IDX_WC`.
///
/// Until it is true, `translate_flags` must not set the PAT bit in any PTE:
/// on a processor without PAT support that bit is reserved in a 4 KiB PTE and
/// setting it raises a reserved-bit #PF.
#[cfg(target_arch = "x86_64")]
static PAT_WC_READY: core::sync::atomic::AtomicBool =
    core::sync::atomic::AtomicBool::new(false);

#[cfg(target_arch = "x86_64")]
#[inline]
fn pat_wc_ready() -> bool {
    PAT_WC_READY.load(core::sync::atomic::Ordering::Relaxed)
}

#[cfg(not(target_arch = "x86_64"))]
#[inline]
fn pat_wc_ready() -> bool { false }

/// Cacheability bits for a leaf 4 KiB PTE over a large surface the CPU only
/// ever writes in bulk — the framebuffer.
///
/// Returns Write Combining (PAT|PWT, index 0b101 = PA5) once `init_pat_bsp` has
/// confirmed PA5 really is WC, and PCD/UC- otherwise. Both are uncached, so the
/// surface stays coherent with the scanout with no cache maintenance; the
/// difference is that WC lets the CPU merge adjacent stores into burst writes,
/// and UC- forbids it. That matters because the console's cost is bulk pixel
/// movement, not individual pixels: a full-screen scroll copies the entire
/// surface, and under UC- every 4 bytes of it is a separate bus transaction.
///
/// WC is weakly ordered, so a caller that publishes the surface to a device
/// must fence first — `framebuffer::fb_flush` does.
///
/// This is deliberately not `translate_flags`: that takes `mm::PageFlags` and
/// serves the general mapping path, while `arch::init` builds the framebuffer
/// mapping from raw `PageTableFlags` before that machinery is available.
pub fn fb_cacheability_flags() -> PageTableFlags {
    if pat_wc_ready() {
        PageTableFlags::PAT_4K | PageTableFlags::WRITE_THROUGH
    } else {
        PageTableFlags::NO_CACHE
    }
}

#[cfg(target_arch = "x86_64")]
unsafe fn rdmsr(msr: u32) -> u64 {
    let lo: u32;
    let hi: u32;
    core::arch::asm!(
        "rdmsr",
        in("ecx")  msr,
        out("eax") lo,
        out("edx") hi,
        options(nomem, nostack, preserves_flags)
    );
    ((hi as u64) << 32) | (lo as u64)
}

/// Install `value` in IA32_PAT on the calling CPU.
///
/// SDM Vol 3A §11.12.4 defers to §11.11.8 (the MTRR change protocol) for
/// changing a PAT entry. The full protocol also enters no-fill cache mode
/// (CR0.CD=1, NW=0) around the change and synchronises every processor at a
/// rendezvous point. Both are omitted here, deliberately:
///
///   * **No-fill mode.** Its purpose is to stop *this* processor filling lines
///     under a memory type that is mid-change. That hazard requires the CPU to
///     hold cached data under a slot whose type is changing. On the BSP under
///     Limine no slot changes at all (the store is value-identical). On the
///     direct-boot path and on every AP, the slots that change have no PTE
///     selecting them at the moment of the change — see `PAT_IDX_WC` and
///     `init_pat_ap`. The `wbinvd` pair below covers the residual. CR0.CD=1 is
///     also not free under virtualisation: KVM treats it as an MMU-wide
///     memory-type event, so paying for it here would add risk, not remove it.
///
///   * **The MP rendezvous.** It exists so no two processors run with different
///     PAT values while a shared mapping is live. We get that ordering
///     structurally instead: the BSP installs its PAT at the top of
///     `arch::init`, long before `smp_init` starts any AP, and each AP installs
///     the identical value as the first thing it executes in Rust. The first
///     mapping that can select a reprogrammed slot is created by `sys_mmap` for
///     a DRM blob, which cannot happen until user space runs — by which point
///     every online CPU has the same PAT.
///
/// CR4.PGE is cleared across the CR3 reload because a `mov cr3, cr3` does not
/// invalidate global pages, and the loader may well have marked its own
/// mappings global.
#[cfg(target_arch = "x86_64")]
unsafe fn write_pat(value: u64) {
    use core::arch::asm;

    let flags = crate::arch_interrupt_save(); // reads RFLAGS, then CLI

    let cr4: u64;
    asm!("mov {}, cr4", out(reg) cr4, options(nomem, nostack));
    let pge = cr4 & (1 << 7);
    if pge != 0 {
        asm!("mov cr4, {}", in(reg) cr4 & !(1u64 << 7), options(nostack));
    }

    asm!("wbinvd", options(nostack));
    asm!(
        "wrmsr",
        in("ecx")  IA32_PAT,
        in("eax")  value as u32,
        in("edx")  (value >> 32) as u32,
        options(nomem, nostack, preserves_flags)
    );
    asm!("wbinvd", options(nostack));
    asm!("mov {t}, cr3", "mov cr3, {t}", t = out(reg) _, options(nostack));

    if pge != 0 {
        asm!("mov cr4, {}", in(reg) cr4, options(nostack));
    }

    crate::arch_interrupt_restore(flags);
}

/// Install a PAT with Write Combining at `PAT_IDX_WC` on the BSP, and publish
/// the exact value so every AP can adopt it verbatim.
///
/// Must run before anything creates a `PageFlags::WRITECOMBINE` mapping and
/// before `smp::smp_init`; `arch::init` calls it first, ahead of even the GDT,
/// because it needs nothing but `rdmsr`/`wrmsr` and the I/O-port UART.
///
/// A processor without CPUID.01H:EDX.PAT[16] leaves `PAT_WC_READY` false and
/// `translate_flags` falls back to PCD (UC-) — exactly the behaviour that
/// shipped before this existed.
#[cfg(target_arch = "x86_64")]
pub unsafe fn init_pat_bsp() {
    use core::sync::atomic::Ordering;

    let feat = core::arch::x86_64::__cpuid(1);
    if feat.edx & (1 << 16) == 0 {
        pat_print(0, 0, false);
        return;
    }

    let before = rdmsr(IA32_PAT);
    let shift = PAT_IDX_WC * 8;
    let want = (before & !(0xFFu64 << shift)) | (PAT_TYPE_WC << shift);
    write_pat(want);

    let after = rdmsr(IA32_PAT);
    PAT_AFTER.store(after, Ordering::Relaxed);

    // Only claim WC once the CPU has actually confirmed it. A hypervisor that
    // silently discards the write leaves us on the PCD/UC- path rather than
    // handing user space a mapping we believe is WC and is not.
    let ok = (after >> shift) & 0xFF == PAT_TYPE_WC;
    PAT_WC_READY.store(ok, Ordering::Release);
    pat_print(before, after, ok);
}

/// Adopt the BSP's PAT on an Application Processor.
///
/// An AP leaves INIT/SIPI with the *reset* PAT, so without this it disagrees
/// with the BSP about every slot the loader changed — under Limine that is
/// PA4, PA5 and PA6, and PA5 is the slot Limine's own WC mappings select. Two
/// processors with different memory types for one physical page is the failure
/// mode that shows up as rare corruption rather than a fault, so this copies
/// the BSP's whole 64-bit value rather than just patching PA5.
///
/// Called as the first statement of `smp::sched_ap_entry`: at that point the AP
/// has executed only the trampoline, touching nothing but its stack and the
/// parameter block, both write-back through PA0 — a slot that is WB in the
/// reset PAT and in the loader's, and which this never changes.
#[cfg(target_arch = "x86_64")]
pub unsafe fn init_pat_ap() {
    use core::sync::atomic::Ordering;
    if !PAT_WC_READY.load(Ordering::Acquire) { return; }
    write_pat(PAT_AFTER.load(Ordering::Relaxed));
}

/// One line of boot evidence for the whole flag: what the loader left in
/// IA32_PAT, what we left, and whether WC is live.
#[cfg(target_arch = "x86_64")]
unsafe fn pat_print(before: u64, after: u64, ok: bool) {
    for b in b"[ARCH] IA32_PAT before=0x" { crate::arch_serial_putc(*b); }
    pt_print_hex64(before);
    for b in b" after=0x" { crate::arch_serial_putc(*b); }
    pt_print_hex64(after);
    for b in b" wc=" { crate::arch_serial_putc(*b); }
    crate::arch_serial_putc(if ok { b'1' } else { b'0' });
    crate::arch_serial_putc(b'\n');
}

pub const PAGE_SIZE: usize = 4096;

/// Mask for physical address bits in a page-table entry (bits 12-47).
/// Bits 48-51 are reserved on 4-level paging and must be zero.
const PHYS_ADDR_MASK: u64 = 0x0000_FFFF_FFFF_F000;

/// Map a single 4 KiB page.
///
/// `pml4_phys` is the PHYSICAL address of the PML4 root (as stored in CR3).
/// All intermediate table nodes are accessed via the HHDM so this function
/// is safe to call both before and after a user PML4 switch.
///
/// Returns `true` on success, `false` if an intermediate page-table node
/// could not be allocated (OOM), or for a user page outside the user half: the
/// table indexes below keep only 48 bits of the address.
pub unsafe fn map_4k(pml4_phys: usize, virt: usize, phys: usize, flags: PageTableFlags) -> bool {
    if virt >= mm::vmm::USER_VA_END && flags.contains(PageTableFlags::USER) { return false; }
    let pt = match leaf_table(pml4_phys, virt, flags) { Some(p) => p, None => return false };
    pt.add((virt >> 12) & 0x1FF).write((phys as u64 & PHYS_ADDR_MASK) | flags.bits());
    true
}

/// The page table that holds the 4 KiB entry of `virt`, made if absent. None: out of memory.
#[inline(always)]
unsafe fn leaf_table(pml4_phys: usize, virt: usize, flags: PageTableFlags) -> Option<*mut u64> {
    let pml4 = mm::phys_to_virt(pml4_phys) as *mut u64;
    let pdpt = ensure_table(pml4, (virt >> 39) & 0x1FF, flags)?;
    let pd = ensure_table(pdpt, (virt >> 30) & 0x1FF, flags)?;
    ensure_table(pd, (virt >> 21) & 0x1FF, flags)
}

/// Unmap a single 4 KiB page and flush the TLB entry.
///
/// `pml4_phys` is the PHYSICAL address of the PML4 root.
/// All table nodes are accessed via the HHDM.
pub unsafe fn unmap_4k(pml4_phys: usize, virt: usize) {
    let pml4_idx = (virt >> 39) & 0x1FF;
    let pdpt_idx = (virt >> 30) & 0x1FF;
    let pd_idx   = (virt >> 21) & 0x1FF;
    let pt_idx   = (virt >> 12) & 0x1FF;

    let pml4 = mm::phys_to_virt(pml4_phys) as *mut u64;
    let pdpt_entry = pml4.add(pml4_idx).read();
    if pdpt_entry & PageTableFlags::PRESENT.bits() == 0 { return; }
    let pdpt = mm::phys_to_virt((pdpt_entry & PHYS_ADDR_MASK) as usize) as *mut u64;

    let pd_entry = pdpt.add(pdpt_idx).read();
    if pd_entry & PageTableFlags::PRESENT.bits() == 0 { return; }
    let pd = mm::phys_to_virt((pd_entry & PHYS_ADDR_MASK) as usize) as *mut u64;

    let pt_entry = pd.add(pd_idx).read();
    if pt_entry & PageTableFlags::PRESENT.bits() == 0 { return; }
    let pt = mm::phys_to_virt((pt_entry & PHYS_ADDR_MASK) as usize) as *mut u64;

    pt.add(pt_idx).write(0);

    // Flush the TLB entry for this virtual address.
    #[cfg(target_arch = "x86_64")]
    core::arch::asm!("invlpg [{addr}]", addr = in(reg) virt, options(nostack));
}

/// Ensure an intermediate page-table node exists at `parent[idx]`, creating
/// it with a zeroed page if absent.
///
/// `parent` is a VIRTUAL (HHDM) pointer to the current level table.
/// Returns a VIRTUAL (HHDM) pointer to the next-level table, or `None` on OOM.
/// Intermediate PTE entries store PHYSICAL addresses (as the hardware expects).
///
/// If the entry already exists, its R/W and U/S flags are OR'd with the
/// requested flags — because all intermediate levels must reflect the union of
/// permissions needed by any child mapping.  For example, if PML4[0] was first
/// created for a read-only segment (R/W=0), a later writable mapping (stack)
/// that shares the same PML4[0] entry would be silently denied writes unless
/// the intermediate entry is upgraded here.
unsafe fn ensure_table(parent: *mut u64, idx: usize, flags: PageTableFlags) -> Option<*mut u64> {
    // Strip NO_EXECUTE; keep only P/W/U for intermediate walk entries.
    let intermediate_flags = flags & (PageTableFlags::PRESENT
        | PageTableFlags::WRITABLE
        | PageTableFlags::USER);

    use core::sync::atomic::{AtomicU64, Ordering};
    let slot = AtomicU64::from_ptr(parent.add(idx));
    let mut new_phys: Option<usize> = None;
    loop {
        let entry = slot.load(Ordering::Acquire);
        if entry & PageTableFlags::PRESENT.bits() != 0 {
            if let Some(p) = new_phys {
                // Lost the install race: release our unused table.
                mm::buddy::free(p, 0);
            }
            // If this is a huge page, we cannot traverse deeper into it.
            if entry & PageTableFlags::HUGE.bits() != 0 {
                return None;
            }
            // Upgrade the existing entry with any newly required W/U bits.
            if entry | intermediate_flags.bits() != entry {
                slot.fetch_or(intermediate_flags.bits(), Ordering::AcqRel);
            }
            let next_phys = (entry & PHYS_ADDR_MASK) as usize;
            return Some(mm::phys_to_virt(next_phys) as *mut u64);
        }
        let table_phys = match new_phys {
            Some(p) => p,
            None => { let p = alloc_zeroed_page(flags.contains(PageTableFlags::USER))?; new_phys = Some(p); p }
        };
        let new = (table_phys as u64 & PHYS_ADDR_MASK) | intermediate_flags.bits();
        if slot.compare_exchange(entry, new, Ordering::AcqRel, Ordering::Acquire).is_ok() {
            return Some(mm::phys_to_virt(table_phys) as *mut u64);
        }
    }
}

/// Allocate and zero a 4 KiB page for an intermediate page-table node.
/// Zeros it via the HHDM virtual address.
/// Returns the PHYSICAL address (for storage in parent PTE), or `None` on OOM.
/// `user`: a table of a process, charged to its cgroup.
unsafe fn alloc_zeroed_page(user: bool) -> Option<usize> {
    let phys = mm::memcg::alloc_table(user)?;
    let virt = mm::phys_to_virt(phys) as *mut u8;
    virt.write_bytes(0, mm::buddy::PAGE_SIZE);
    Some(phys)
}

// ── Targeted TLB shootdown ────────────────────────────────────────────────────
//
// Every CR3 write goes through `arch_set_page_table` /
// `arch_load_kernel_page_table` (or reloads the same root), and this kernel
// uses neither PCID nor global user pages, so a CPU caches translations of a
// user root only while that root is in its CR3. `LOADED_ROOT[cpu]` publishes
// that root. A flush of root R therefore only has to reach the CPUs whose
// slot holds R — for a single-threaded process, none but the local one: no
// IPI at all. Before 2026-09-25 every flush reloaded CR3 on ALL CPUs and
// waited for all of them, twice per CoW promotion.
//
// Ordering (Dekker): a CPU stores its slot (SeqCst) before loading CR3; an
// initiator writes the PTE, fences (SeqCst), then reads the slots. Either the
// initiator sees the new root and IPIs that CPU, or the CPU's CR3 load comes
// after the PTE store and walks the new entry.
//
// Acknowledgement is a per-CPU generation: the target bumps
// `FLUSH_GEN[cpu]` *before* it reloads CR3 (in the IPI handler, or in a lock
// spin loop via `arch_tlb_service_pending`), so an initiator that saw the
// generation move knows a full flush of that CPU starts after its PTE store
// with nothing in between that touches user memory. No global initiator
// lock is needed: concurrent initiators each wait on their own snapshot.
//
// The wait stays bounded. This kernel runs syscalls and the scheduler with
// IF=0; a target spinning on a lock with IRQs masked cannot take the IPI.
// The two spins that matter — a sibling thread waiting for this address
// space's `busy` flag (the initiator holds it) and RUN_QUEUE — service
// pending flushes themselves. Anything else hits the timeout; the IPI stays
// pended and is taken before that CPU next runs user code (as before).

use core::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};

/// CPUs (by dense CPU index, `arch_cpu_id()`) the targeted protocol tracks:
/// all of them. The pending-ack set is a `u64` bitmask, hence the bound.
const TRACK: usize = sched::MAX_CPUS;
const _: () = assert!(TRACK <= 64, "flush_remote keeps its ack set in a u64");

/// Root currently in each CPU's CR3 (0 = never loaded a user root).
static LOADED_ROOT: [AtomicUsize; TRACK] = [const { AtomicUsize::new(0) }; TRACK];
/// A flush was requested of this CPU and not yet performed.
static FLUSH_REQ: [AtomicBool; TRACK] = [const { AtomicBool::new(false) }; TRACK];
/// Bumped by each CPU immediately before every requested full flush.
static FLUSH_GEN: [AtomicU64; TRACK] = [const { AtomicU64::new(0) }; TRACK];

/// Pages up to which the local CPU uses `invlpg` instead of a CR3 reload.
const LOCAL_INVLPG_MAX: usize = 32;
/// Initiator ack-wait bound, in spin iterations (the pre-existing bound).
const ACK_SPINS: usize = 200_000;

/// This CPU's index into the tables above. Before any AP is online only the
/// BSP (index 0) runs.
#[inline]
fn this_cpu() -> usize {
    if super::smp::active_cpu_count() <= 1 { 0 } else { unsafe { super::smp::arch_cpu_id() } }
}

#[inline]
pub(super) unsafe fn reload_cr3() {
    core::arch::asm!("mov {tmp}, cr3", "mov cr3, {tmp}", tmp = out(reg) _, options(nostack));
}

/// Record that this CPU is about to load `root` (called before the CR3 write).
#[inline]
fn publish_root(root: usize) {
    let c = this_cpu();
    if c < TRACK { LOADED_ROOT[c].swap(root, Ordering::SeqCst); }
}

/// Mask interrupts; true if they were enabled.
#[inline(always)]
unsafe fn irq_off() -> bool {
    let f: u64;
    core::arch::asm!("pushfq", "pop {f}", "cli", f = out(reg) f);
    f & 0x200 != 0
}

#[inline(always)]
unsafe fn irq_restore(was_on: bool) {
    if was_on { core::arch::asm!("sti", options(nomem, nostack)); }
}

/// Test hook (`ktest=tlback`): when armed, records whether IRQs are masked between taking a
/// request and the CR3 reload. 0 unset, 1 masked, 2 enabled. Armed for one CPU (index + 1), so that an
/// acknowledgement on another CPU cannot overwrite the result.
static ACK_PROBE_ARMED: AtomicUsize = AtomicUsize::new(0);
static ACK_PROBE_IF: AtomicUsize = AtomicUsize::new(0);

/// Only reached with a request pending, never on the no-request path.
#[cold]
#[inline(never)]
fn ack_probe() {
    let armed = ACK_PROBE_ARMED.load(Ordering::Relaxed);
    if armed == 0 || armed != this_cpu() + 1 { return; }
    let f: u64;
    unsafe { core::arch::asm!("pushfq", "pop {f}", f = out(reg) f); }
    ACK_PROBE_IF.store(if f & 0x200 != 0 { 2 } else { 1 }, Ordering::Relaxed);
}

/// `ktest=tlback`: post a request to this CPU with IRQs enabled, ack it through `service_flush` and then through
/// `arch_set_page_table`. Returns (IRQs were masked in the ack window of each path, IRQs enabled again afterwards).
pub fn ktest_ack_irq_state() -> (bool, bool, bool) {
    fn irqs_on() -> bool {
        let f: u64;
        unsafe { core::arch::asm!("pushfq", "pop {f}", f = out(reg) f); }
        f & 0x200 != 0
    }
    /// One path with a request pending and IRQs on: (probe value, IRQs on afterwards).
    unsafe fn one(path: unsafe fn()) -> (usize, bool) {
        // A real shootdown IPI can take the request between `sti` and the call; the probe then stays 0: again.
        for _ in 0..100 {
            let c = this_cpu();
            if c >= TRACK { break; }
            ACK_PROBE_IF.store(0, Ordering::Relaxed);
            ACK_PROBE_ARMED.store(c + 1, Ordering::Relaxed);
            FLUSH_REQ[c].store(true, Ordering::SeqCst);
            core::arch::asm!("sti", options(nostack));
            path();
            let on = irqs_on();
            core::arch::asm!("cli", options(nostack));
            ACK_PROBE_ARMED.store(0, Ordering::Relaxed);
            let v = ACK_PROBE_IF.load(Ordering::Relaxed);
            if v != 0 { return (v, on); }
        }
        (0, false)
    }
    unsafe fn by_service() { service_flush(); }
    unsafe fn by_switch() { arch_set_page_table(arch_get_current_root()); }
    unsafe {
        let was = irq_off();
        let (a, on_a) = one(by_service);
        let (b, on_b) = one(by_switch);
        irq_restore(was);
        (a == 1, b == 1, on_a && on_b)
    }
}

/// Take and perform this CPU's pending flush request, if any. Used by the
/// IPI handler and by IRQ-masked spin loops so an initiator is never left
/// waiting on a CPU that is itself waiting for the initiator's lock.
///
/// The acknowledgement (generation bump) and the CR3 reload are one unit: the initiator reuses the
/// memory as soon as it sees the new generation, so an interrupt handler running in between would
/// still use the old translations. Callers may have IRQs on; they are masked from the moment a
/// request is seen until the reload is done, and the CPU is looked up again under the mask: a caller
/// preempted and moved after the first look would otherwise acknowledge for a CPU whose TLB it does
/// not flush. The no-request path stays one relaxed load.
#[inline]
fn service_flush() -> bool {
    let c = this_cpu();
    if c >= TRACK { return false; }
    if !FLUSH_REQ[c].load(Ordering::Relaxed) { return false; }
    let was = unsafe { irq_off() };
    let c = this_cpu();
    let took = c < TRACK && FLUSH_REQ[c].swap(false, Ordering::AcqRel);
    if took {
        ack_probe();
        FLUSH_GEN[c].fetch_add(1, Ordering::SeqCst);
        unsafe { reload_cr3(); }
    }
    unsafe { irq_restore(was); }
    took
}

/// TLB-shootdown IPI (vector 0xFD) body: flush, whether or not a request is
/// flagged (a broadcast also reaches CPUs the initiator does not wait for).
pub fn tlb_shootdown_irq_body() {
    let c = this_cpu();
    if c < TRACK {
        FLUSH_REQ[c].store(false, Ordering::Release);
        FLUSH_GEN[c].fetch_add(1, Ordering::SeqCst);
    }
    unsafe { reload_cr3(); }
}

#[no_mangle]
pub extern "C" fn arch_tlb_service_pending() {
    if super::smp::active_cpu_count() <= 1 { return; }
    if service_flush() {
        mm::paging::tlbstat::SERVICED.fetch_add(1, Ordering::Relaxed);
    }
}

/// `flush_remote` pseudo-root: every online CPU, whatever root it runs on.
const KERNEL_ALL: usize = usize::MAX - 1;

/// `tlb.ipicast=0` sends one IPI per target CPU (the old behaviour).
pub static IPICAST_OFF: AtomicBool = AtomicBool::new(false);

/// Send the shootdown IPI to every CPU in `mask` (dense indexes, never `me`).
/// All online CPUs but self: one all-but-self shorthand write. Otherwise, on
/// x2APIC, one logical-mode write per 16-ID cluster. Extra receivers (CPUs
/// started but not yet counted online) only reload CR3 and bump their gen;
/// CPUs parked with IRQs masked or in wait-for-SIPI ignore the vector, and
/// their `LOADED_ROOT` never matches so nobody waits for them.
/// Returns the number of IPIs (ICR writes) actually sent.
unsafe fn send_shootdown(mask: u64, me: usize, ncpus: usize) -> u64 {
    use super::{apic, smp};
    if IPICAST_OFF.load(Ordering::Relaxed) || mask.count_ones() < 2 {
        let mut m = mask;
        while m != 0 { let c = m.trailing_zeros() as usize; m &= m - 1; smp::send_tlb_shootdown_ipi(c); }
        return mask.count_ones() as u64;
    }
    let all = if ncpus >= 64 { !0u64 } else { (1u64 << ncpus) - 1 } & !(1u64 << me);
    if mask == all {
        smp::send_tlb_shootdown_broadcast();
        return 1;
    }
    if !apic::is_x2apic() {
        let mut m = mask;
        while m != 0 { let c = m.trailing_zeros() as usize; m &= m - 1; smp::send_tlb_shootdown_ipi(c); }
        return mask.count_ones() as u64;
    }
    let mut sent = 0u64;
    // Group by x2APIC cluster (id >> 4); logical dest = cluster << 16 | bitmap.
    let mut m = mask;
    while m != 0 {
        let c = m.trailing_zeros() as usize;
        m &= m - 1;
        let id = super::cpus::apic_id_of(c);
        if id == super::cpus::NO_APIC { continue; }
        let cluster = id >> 4;
        let mut bits = 1u32 << (id & 15);
        let mut rest = m;
        while rest != 0 {
            let d = rest.trailing_zeros() as usize;
            rest &= rest - 1;
            let did = super::cpus::apic_id_of(d);
            if did != super::cpus::NO_APIC && did >> 4 == cluster {
                bits |= 1 << (did & 15);
                m &= !(1u64 << d);
            }
        }
        apic::send_ipi((cluster << 16) | bits, apic::ICR_LOGICAL | apic::ICR_ASSERT | smp::TLB_SHOOTDOWN_VECTOR);
        sent += 1;
    }
    sent
}

/// Send the shootdown IPIs for `root` (`usize::MAX`: every CPU that ever
/// loaded a user root) and record whom to wait for in `t`. Does not wait.
unsafe fn flush_remote_start(root: usize, t: &mut mm::paging::FlushTicket) {
    use mm::paging::tlbstat as ts;
    t.mask = 0;
    t.root = root;
    let ncpus = super::smp::active_cpu_count();
    if ncpus <= 1 { return; }
    let me = this_cpu();
    // Pairs with the SeqCst slot store in `publish_root`.
    core::sync::atomic::fence(Ordering::SeqCst);
    // Every CPU is tracked (TRACK == MAX_CPUS). If that ever broke, an empty ticket would read as
    // "acknowledged" and the memory would be reused under a live translation: stop instead.
    assert!(me < TRACK && ncpus <= TRACK, "TLB shootdown: untracked CPU");
    let mut mask: u64 = 0;
    for c in 0..ncpus {
        if c == me { continue; }
        let loaded = LOADED_ROOT[c].load(Ordering::SeqCst);
        let hit = if root == KERNEL_ALL {
            c < ncpus // every online CPU: kernel mappings are cached on all of them
        } else if root == usize::MAX {
            loaded != 0 && loaded != KERNEL_CR3.load(Ordering::Relaxed)
        } else { loaded == root };
        if !hit { continue; }
        t.set_generation(c, FLUSH_GEN[c].load(Ordering::SeqCst));
        FLUSH_REQ[c].store(true, Ordering::SeqCst);
        mask |= 1 << c;
    }
    if mask == 0 { return; }
    // Every FLUSH_REQ / gens write above precedes the send (send_ipi fences).
    let sent = send_shootdown(mask, me, ncpus);
    ts::REMOTE_FLUSHES.fetch_add(1, Ordering::Relaxed);
    ts::IPIS.fetch_add(sent, Ordering::Relaxed);
    t.mask = mask;
}

/// Drop from the ticket every CPU that has acknowledged; true when none left.
/// Acks latch: a CPU that left the root and came back is not waited for again
/// once seen (and one never seen still has its IPI pended).
fn flush_remote_poll(t: &mut mm::paging::FlushTicket) -> bool {
    let mut m = t.mask;
    while m != 0 {
        let c = m.trailing_zeros() as usize;
        m &= m - 1;
        // SAFETY: `c` is in the mask, so `flush_remote_start` wrote its generation.
        let moved = FLUSH_GEN[c].load(Ordering::Acquire) != unsafe { t.generation(c) };
        // A CPU that switched to another root reloaded CR3 already
        // (the kernel-root store follows its CR3 write; a user-root
        // store precedes one that runs before any user access).
        let left = t.root != usize::MAX && t.root != KERNEL_ALL && LOADED_ROOT[c].load(Ordering::Acquire) != t.root;
        if moved || left { t.mask &= !(1 << c); }
    }
    t.mask == 0
}

/// Wait, bounded, for the ticket. True when every CPU acknowledged; false on
/// timeout (the caller must then NOT free what the flush protects).
unsafe fn flush_remote_wait(t: &mut mm::paging::FlushTicket) -> bool {
    use mm::paging::tlbstat as ts;
    if t.mask == 0 { return true; }
    let t0 = ts::now_ns();
    let mut spins = 0usize;
    let mut ok = true;
    while !flush_remote_poll(t) {
        // Two initiators waiting on each other with IRQs masked would each
        // time out; answer requests aimed at this CPU while waiting.
        service_flush();
        core::hint::spin_loop();
        spins += 1;
        if spins > ACK_SPINS {
            ts::TIMEOUTS.fetch_add(1, Ordering::Relaxed);
            ok = false;
            break;
        }
    }
    ts::add(&ts::WAIT_NS, &ts::WAIT_MAX_NS, ts::now_ns().saturating_sub(t0));
    ok
}

unsafe fn flush_remote(root: usize) {
    let mut t = mm::paging::FlushTicket::EMPTY;
    flush_remote_start(root, &mut t);
    // Nobody hears of a CPU that did not answer in time, so this waits longer than a caller with a ticket of its own. What a
    // flush protects from being used again must still go by a ticket.
    for _ in 0..8 { if flush_remote_wait(&mut t) { return; } }
}

unsafe fn flush_local(root: usize, va: usize, pages: usize) {
    if arch_get_current_root() == root {
        if pages <= LOCAL_INVLPG_MAX {
            for i in 0..pages {
                core::arch::asm!("invlpg [{a}]", a = in(reg) va + i * 4096, options(nostack));
            }
        } else {
            reload_cr3();
        }
    }
}

/// Invalidate `pages` pages at `va` of the address space rooted at `root`
/// (`pages == usize::MAX`: the whole address space) on every CPU that may
/// cache it: `invlpg`/CR3 reload locally if this CPU has it loaded, a
/// targeted IPI to each other CPU that has it loaded.
#[no_mangle]
pub unsafe extern "C" fn arch_tlb_flush_range(root: usize, va: usize, pages: usize) {
    mm::paging::tlbstat::FLUSHES.fetch_add(1, Ordering::Relaxed);
    flush_local(root, va, pages);
    flush_remote(root);
}

/// Like `arch_tlb_flush_range` but does not wait for remote CPUs: the local
/// flush is done, IPIs are sent, `t` records who must still acknowledge.
#[no_mangle]
pub unsafe extern "C" fn arch_tlb_flush_range_start(
    root: usize, va: usize, pages: usize, t: *mut mm::paging::FlushTicket)
{
    mm::paging::tlbstat::FLUSHES.fetch_add(1, Ordering::Relaxed);
    flush_local(root, va, pages);
    flush_remote_start(root, &mut *t);
}

#[no_mangle]
pub unsafe extern "C" fn arch_tlb_flush_poll(t: *mut mm::paging::FlushTicket) -> bool {
    flush_remote_poll(&mut *t)
}

#[no_mangle]
pub unsafe extern "C" fn arch_tlb_flush_wait(t: *mut mm::paging::FlushTicket) -> bool {
    flush_remote_wait(&mut *t)
}

/// Invalidate one page on this CPU only (a permission upgrade on the
/// current root; x86 re-walks after a #PF anyway).
#[no_mangle]
pub unsafe extern "C" fn arch_tlb_flush_local_page(va: usize) {
    core::arch::asm!("invlpg [{a}]", a = in(reg) va, options(nostack));
}

/// Flush after a change to a KERNEL mapping (kva/kstack unmap): reaches every
/// online CPU, including those idling or reaping on the kernel CR3, which
/// `arch_tlb_shootdown_all` skips.
#[no_mangle]
pub unsafe extern "C" fn arch_tlb_shootdown_kernel() {
    mm::paging::tlbstat::FLUSHES.fetch_add(1, Ordering::Relaxed);
    reload_cr3();
    flush_remote(KERNEL_ALL);
}

/// `arch_tlb_shootdown_kernel` without the wait: the ticket tracks this request's own acks.
#[no_mangle]
pub unsafe extern "C" fn arch_tlb_shootdown_kernel_start(t: *mut mm::paging::FlushTicket) {
    mm::paging::tlbstat::FLUSHES.fetch_add(1, Ordering::Relaxed);
    reload_cr3();
    flush_remote_start(KERNEL_ALL, &mut *t);
}

/// Flush all user translations on every CPU that has any user root loaded.
#[no_mangle]
pub unsafe extern "C" fn arch_tlb_shootdown_all() {
    mm::paging::tlbstat::FLUSHES.fetch_add(1, Ordering::Relaxed);
    reload_cr3();
    flush_remote(usize::MAX);
}

/// `arch_tlb_shootdown_all` without the wait: the ticket tracks this request's own acks.
#[no_mangle]
pub unsafe extern "C" fn arch_tlb_shootdown_all_start(t: *mut mm::paging::FlushTicket) {
    mm::paging::tlbstat::FLUSHES.fetch_add(1, Ordering::Relaxed);
    reload_cr3();
    flush_remote_start(usize::MAX, &mut *t);
}


// ── Kernel page-table root ────────────────────────────────────────────────────

/// The boot (Limine) CR3 — the canonical kernel page table, captured once
/// before any user address space is loaded.  Never freed.
static KERNEL_CR3: AtomicUsize = AtomicUsize::new(0);

/// Record the currently loaded CR3 as the kernel root.  Called from arch
/// `init()` on the BSP before any user task can run.
pub unsafe fn capture_kernel_root() {
    KERNEL_CR3.store(arch_get_current_root(), Ordering::Release);
}

/// Switch this CPU back to the kernel page table.
///
/// The scheduler calls this after every switch-back so no CPU is ever left
/// idling (or reaping) on a *task's* CR3: when a task exits, its page tables
/// are freed and reused — a CPU still holding that CR3 triple-faults on its
/// next TLB miss (or on the CR3 reload in the TLB-shootdown IPI handler).
#[no_mangle]
pub unsafe extern "C" fn arch_load_kernel_page_table() {
    let root = KERNEL_CR3.load(Ordering::Acquire);
    if root == 0 { return; } // pre-capture (early boot): current CR3 is the kernel's
    #[cfg(target_arch = "x86_64")]
    core::arch::asm!("mov cr3, {r}", r = in(reg) root, options(nostack));
    // After the CR3 write: this CPU no longer caches any user root.
    publish_root(root);
}

// ── arch_set_page_table ───────────────────────────────────────────────────────

/// Load `root` into CR3.
///
/// If `root` is 0 we leave CR3 unchanged — the kernel identity map stays
/// active and there is no user-space mapping to switch away from.
/// Called by the scheduler immediately before every `cpu_switch_to` into a
/// user task, and with 0 on return to the scheduler idle loop.
#[no_mangle]
pub unsafe extern "C" fn arch_get_current_root() -> usize {
    let cr3: usize;
    core::arch::asm!("mov {}, cr3", out(reg) cr3, options(nomem, nostack));
    cr3 & !0xFFF
}

/// On x86-64 there is one page table for the whole address space (kernel and
/// user split by VA range), so the kernel root is the same as the current root.
#[no_mangle]
pub unsafe extern "C" fn arch_get_kernel_root() -> usize {
    arch_get_current_root()
}

#[no_mangle]
pub unsafe extern "C" fn arch_set_page_table(root: usize) {
    if root != 0 {
        // Before the CR3 write: see "Targeted TLB shootdown" above.
        publish_root(root);
        // The CR3 write below is a full flush: ack a pending shootdown request now
        // (generation first, as service_flush does) so a sibling that sleeps
        // mid-syscall acks at the switch, not at its next user return. Ack and CR3 write stay
        // under one IRQ mask (see service_flush).
        {
            let c = this_cpu();
            if c < TRACK && mm::paging::TLB_OFF.load(Ordering::Relaxed) & 4 == 0 && FLUSH_REQ[c].load(Ordering::Relaxed) {
                let was = irq_off();
                let c = this_cpu();
                if c < TRACK && FLUSH_REQ[c].swap(false, Ordering::AcqRel) {
                    ack_probe();
                    FLUSH_GEN[c].fetch_add(1, Ordering::SeqCst);
                }
                #[cfg(target_arch = "x86_64")]
                core::arch::asm!("mov cr3, {r}", r = in(reg) root as u64, options(nostack));
                irq_restore(was);
                return;
            }
        }
        #[cfg(target_arch = "x86_64")]
        core::arch::asm!(
            "mov cr3, {r}",
            r = in(reg) root as u64,
            options(nostack)
        );
    }
}

// ── arch_alloc_page_table_root ────────────────────────────────────────────────

/// Walk one page-table level for diagnostics.
/// Returns the physical address bits + flags of the entry, or 0 if not present.
unsafe fn pt_entry(table_phys: usize, hhdm: usize, idx: usize) -> u64 {
    let table = (table_phys + hhdm) as *const u64;
    table.add(idx).read()
}

/// Print a hex64 value to the COM1 serial port.
unsafe fn pt_print_hex64(v: u64) {
    for i in (0..16).rev() {
        let nibble = ((v >> (i * 4)) & 0xF) as u8;
        crate::arch_serial_putc(if nibble < 10 { b'0' + nibble } else { b'a' + nibble - 10 });
    }
}

/// Walk and print the 4-level page-table chain for `virt` using `pml4_phys`.
/// Prints each entry and whether it has the XD (NX) bit set.
pub unsafe fn debug_walk_pte(pml4_phys: usize, virt: usize) {
    let hhdm    = mm::phys_to_virt(0);
    let idx4    = (virt >> 39) & 0x1FF;
    let idx3    = (virt >> 30) & 0x1FF;
    let idx2    = (virt >> 21) & 0x1FF;
    let idx1    = (virt >> 12) & 0x1FF;

    // PML4
    let e4 = pt_entry(pml4_phys, hhdm, idx4);
    for b in b"  PML4[" { crate::arch_serial_putc(*b); }
    pt_print_hex64(idx4 as u64);
    for b in b"]=0x" { crate::arch_serial_putc(*b); }
    pt_print_hex64(e4);
    if e4 >> 63 != 0 { for b in b" XD!" { crate::arch_serial_putc(*b); } }
    crate::arch_serial_putc(b'\n');
    if e4 & 1 == 0 { return; }

    // PDPT
    let pdpt_phys = (e4 & 0x000F_FFFF_FFFF_F000) as usize;
    let e3 = pt_entry(pdpt_phys, hhdm, idx3);
    for b in b"  PDPT[" { crate::arch_serial_putc(*b); }
    pt_print_hex64(idx3 as u64);
    for b in b"]=0x" { crate::arch_serial_putc(*b); }
    pt_print_hex64(e3);
    if e3 >> 63 != 0 { for b in b" XD!" { crate::arch_serial_putc(*b); } }
    crate::arch_serial_putc(b'\n');
    if e3 & 1 == 0 { return; }
    if e3 & (1 << 7) != 0 { for b in b"  (1GB page)\n" { crate::arch_serial_putc(*b); } return; }

    // PD
    let pd_phys = (e3 & 0x000F_FFFF_FFFF_F000) as usize;
    let e2 = pt_entry(pd_phys, hhdm, idx2);
    for b in b"  PD[" { crate::arch_serial_putc(*b); }
    pt_print_hex64(idx2 as u64);
    for b in b"]=0x" { crate::arch_serial_putc(*b); }
    pt_print_hex64(e2);
    if e2 >> 63 != 0 { for b in b" XD!" { crate::arch_serial_putc(*b); } }
    crate::arch_serial_putc(b'\n');
    if e2 & 1 == 0 { return; }
    if e2 & (1 << 7) != 0 { for b in b"  (2MB page)\n" { crate::arch_serial_putc(*b); } return; }

    // PT
    let pt_phys = (e2 & 0x000F_FFFF_FFFF_F000) as usize;
    let e1 = pt_entry(pt_phys, hhdm, idx1);
    for b in b"  PT[" { crate::arch_serial_putc(*b); }
    pt_print_hex64(idx1 as u64);
    for b in b"]=0x" { crate::arch_serial_putc(*b); }
    pt_print_hex64(e1);
    if e1 >> 63 != 0 { for b in b" XD!" { crate::arch_serial_putc(*b); } }
    crate::arch_serial_putc(b'\n');
}

/// Allocate a zeroed 4 KiB page to serve as a process's PML4 root.
///
/// Returns the physical address of the page, or 0 on OOM.
/// Called by `sched::spawn_user` via an `extern "C"` declaration.
#[no_mangle]
pub unsafe extern "C" fn arch_alloc_page_table_root() -> usize {
    match mm::memcg::alloc_table(true) {
        Some(phys) => {
            let hhdm_offset = mm::phys_to_virt(0);
            let new_pml4 = (phys + hhdm_offset) as *mut u64;

            for i in 0..512 {
                new_pml4.add(i).write(0);
            }

            // Read CR3; mask off flag bits [11:0] to get the physical address.
            let cr3_raw: usize;
            core::arch::asm!("mov {}, cr3", out(reg) cr3_raw, options(nomem, nostack));
            let cr3_phys = cr3_raw & !0xFFF;

            let src_pml4 = (cr3_phys + hhdm_offset) as *const u64;
            for i in 256..512 {
                new_pml4.add(i).write(src_pml4.add(i).read());
            }

            phys
        }
        None => 0,
    }
}

// ── arch_free_user_page_tables ───────────────────────────────────────────────

/// Free every intermediate page-table node reachable from the USER half of
/// the PML4 rooted at `pml4_phys` (entries 0..256), returning how many 4 KiB
/// table pages were released. The root itself is left to the caller.
///
/// The kernel half (256..512) is a copy of the boot PML4's entries and shares
/// its PDPT/PD/PT nodes with every other address space, so it is never walked.
/// Leaf frames are the VMA layer's business and are not touched here: this
/// walk releases only the nodes `ensure_table` allocated on the way down.
/// Huge-page entries are leaves and are skipped.
#[no_mangle]
pub unsafe extern "C" fn arch_free_user_page_tables(pml4_phys: usize) -> usize {
    let present = PageTableFlags::PRESENT.bits();
    let huge = PageTableFlags::HUGE.bits();
    let mut freed = 0usize;
    let pml4 = mm::phys_to_virt(pml4_phys) as *mut u64;
    for i in 0..256 {
        let e4 = pml4.add(i).read();
        if e4 & present == 0 { continue; }
        let pdpt_phys = (e4 & PHYS_ADDR_MASK) as usize;
        let pdpt = mm::phys_to_virt(pdpt_phys) as *mut u64;
        for j in 0..512 {
            let e3 = pdpt.add(j).read();
            if e3 & present == 0 || e3 & huge != 0 { continue; }
            let pd_phys = (e3 & PHYS_ADDR_MASK) as usize;
            let pd = mm::phys_to_virt(pd_phys) as *mut u64;
            for k in 0..512 {
                let e2 = pd.add(k).read();
                if e2 & present == 0 || e2 & huge != 0 { continue; }
                mm::buddy::free((e2 & PHYS_ADDR_MASK) as usize, 0);
                freed += 1;
            }
            mm::buddy::free(pd_phys, 0);
            freed += 1;
            mm::vmm::teardown_tables_point();
        }
        mm::buddy::free(pdpt_phys, 0);
        freed += 1;
        pml4.add(i).write(0);
    }
    freed
}

/// Count the page-table pages below the user root, from address `from` on, looking into about `max` directories in one call. `*next`:
/// where to go on, `usize::MAX` after the last one.
#[no_mangle]
pub unsafe extern "C" fn arch_count_user_tables(pml4_phys: usize, from: usize, max: usize, next: *mut usize) -> usize {
    const ADDR: u64 = 0x0000_FFFF_FFFF_F000;
    let is_table = |e: u64| e & PageTableFlags::PRESENT.bits() != 0 && e & PageTableFlags::HUGE.bits() == 0;
    let (mut n, mut seen) = (0usize, 0usize);
    let t0 = mm::phys_to_virt(pml4_phys) as *const u64;
    for i in (from >> 39)..256 {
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

/// True if the 512-entry table at HHDM pointer `t` holds no entry at all.
unsafe fn table_is_empty(t: *const u64) -> bool {
    (0..512).all(|i| t.add(i).read() == 0)
}

/// Unlink every PT, PD and PDPT of the USER half (PML4 entries 0..256) that
/// covers part of `[va, end)` and is empty, bottom-up, passing each unlinked
/// node to `sink`. The kernel half is shared with every other root and is
/// never reached: `end` is clamped to the top of the user half. Huge entries
/// are leaves and are skipped. Nothing is freed here; see
/// `mm::paging::prune_user_page_tables` for the flush the caller owes first.
#[no_mangle]
pub unsafe extern "C" fn arch_prune_user_tables(
    pml4_phys: usize, va: usize, end: usize,
    sink: extern "C" fn(*mut u8, usize), ctx: *mut u8,
) -> usize {
    const USER_TOP: usize = 1 << 47;
    let end = end.min(USER_TOP);
    if va >= end { return 0; }
    let last = end - 1;
    let present = PageTableFlags::PRESENT.bits();
    let huge = PageTableFlags::HUGE.bits();
    let mut n = 0usize;
    let pml4 = mm::phys_to_virt(pml4_phys) as *mut u64;
    for i in (va >> 39)..=(last >> 39) {
        let e4 = pml4.add(i).read();
        if e4 & present == 0 { continue; }
        let pdpt_phys = (e4 & PHYS_ADDR_MASK) as usize;
        let pdpt = mm::phys_to_virt(pdpt_phys) as *mut u64;
        let b4 = i << 39;
        let (lo4, hi4) = (va.max(b4), last.min(b4 + (1 << 39) - 1));
        for j in ((lo4 >> 30) & 511)..=((hi4 >> 30) & 511) {
            let e3 = pdpt.add(j).read();
            if e3 & present == 0 || e3 & huge != 0 { continue; }
            let pd_phys = (e3 & PHYS_ADDR_MASK) as usize;
            let pd = mm::phys_to_virt(pd_phys) as *mut u64;
            let b3 = b4 + (j << 30);
            let (lo3, hi3) = (lo4.max(b3), hi4.min(b3 + (1 << 30) - 1));
            for k in ((lo3 >> 21) & 511)..=((hi3 >> 21) & 511) {
                let e2 = pd.add(k).read();
                if e2 & present == 0 || e2 & huge != 0 { continue; }
                let pt_phys = (e2 & PHYS_ADDR_MASK) as usize;
                if table_is_empty(mm::phys_to_virt(pt_phys) as *const u64) {
                    pd.add(k).write(0);
                    sink(ctx, pt_phys);
                    n += 1;
                }
            }
            if table_is_empty(pd) {
                pdpt.add(j).write(0);
                sink(ctx, pd_phys);
                n += 1;
            }
        }
        if table_is_empty(pdpt) {
            pml4.add(i).write(0);
            sink(ctx, pdpt_phys);
            n += 1;
        }
    }
    n
}

/// x86-64 maps nothing into the user half behind the VMA layer's back.
#[no_mangle]
pub unsafe extern "C" fn arch_user_reserved_range(_i: usize, _out: *mut usize) -> bool { false }

// ── arch_map_page / arch_unmap_page ──────────────────────────────────────────
// Resolved at link time by mm::paging — no circular crate dependency.

/// Translate mm::PageFlags bits to x86-64 page-table flags.
fn translate_flags(bits: u64) -> PageTableFlags {
    use mm::paging::PageFlags;
    let src = PageFlags::from_bits_truncate(bits);
    let mut f = PageTableFlags::empty();
    if src.contains(PageFlags::PRESENT)  { f |= PageTableFlags::PRESENT; }
    if src.contains(PageFlags::WRITABLE) { f |= PageTableFlags::WRITABLE; }
    if src.contains(PageFlags::USER)     { f |= PageTableFlags::USER; }
    // Cacheability. The PTE carries a 3-bit index (PAT:PCD:PWT) into IA32_PAT;
    // this kernel uses exactly two of the eight entries.
    //
    // MMIO and NOCACHE take PCD alone (index 0b010 = PA2 = UC-), unchanged, and
    // deliberately first: a device BAR must stay strongly ordered even if a
    // caller also passes WRITECOMBINE. The precedence matches AArch64's.
    //
    // WRITECOMBINE takes PAT|PWT (index 0b101 = PA5), which `init_pat_bsp` has
    // guaranteed is Write Combining — real write combining, not the UC- that
    // stood in for it before there was any IA32_PAT setup here. That matters
    // because WC is what the *host* asked for: a host-visible virtio-gpu blob
    // is memory Mesa streams uploads through, and UC turns every store into its
    // own bus transaction where WC coalesces them into full-line bursts.
    //
    // If PAT could not be programmed (no CPUID.01H:EDX.PAT, or the write did
    // not stick) `pat_wc_ready` is false and this falls back to PCD/UC- — the
    // previous behaviour, which is strictly stronger and was verified correct.
    // The fallback must never be "leave both bits clear": that is PA0 = WB, a
    // cached alias of host memory, which is the bug this all exists to prevent.
    if src.contains(PageFlags::NOCACHE) || src.contains(PageFlags::MMIO) {
        f |= PageTableFlags::NO_CACHE;
    } else if src.contains(PageFlags::WRITECOMBINE) {
        if pat_wc_ready() {
            f |= PageTableFlags::PAT_4K | PageTableFlags::WRITE_THROUGH;
        } else {
            f |= PageTableFlags::NO_CACHE;
        }
    }
    // NO_EXECUTE if EXECUTE is NOT requested.
    if !src.contains(PageFlags::EXECUTE) { f |= PageTableFlags::NO_EXECUTE; }
    f
}

#[no_mangle]
pub unsafe extern "C" fn arch_map_page(
    page_table_root: usize, // physical address of PML4
    virt: usize,
    phys: usize,
    flags: u64,
) -> bool {
    let mut f = translate_flags(flags);
    f |= PageTableFlags::PRESENT; // Always set present bit for valid mappings
    map_4k(page_table_root, virt, phys, f)
}

/// `arch_map_page` for `n` consecutive pages from `virt` with the frames `frames[..n]`: one walk per page table. Returns
/// how many were mapped (fewer: no memory for a table).
#[no_mangle]
pub unsafe extern "C" fn arch_map_run(page_table_root: usize, virt: usize, frames: *const usize, n: usize, flags: u64) -> usize {
    let f = translate_flags(flags) | PageTableFlags::PRESENT;
    let mut done = 0usize;
    while done < n {
        let va = virt + (done << 12);
        let first = (va >> 12) & 0x1FF;
        let take = (512 - first).min(n - done);
        let pt = match leaf_table(page_table_root, va, f) { Some(p) => p, None => break };
        for i in 0..take {
            pt.add(first + i).write_volatile((*frames.add(done + i) as u64 & PHYS_ADDR_MASK) | f.bits());
        }
        done += take;
    }
    done
}

/// Map `pages` pages from `virt` to the physical run from `phys`; the entries are not present yet. One walk per leaf
/// table (2 MiB) instead of one per page. Returns the pages mapped, fewer only when a table could not be allocated.
#[no_mangle]
pub unsafe extern "C" fn arch_map_block(page_table_root: usize, virt: usize, phys: usize, pages: usize, flags: u64) -> usize {
    let f = translate_flags(flags) | PageTableFlags::PRESENT;
    let mut done = 0;
    while done < pages {
        let va = virt + (done << 12);
        let first = (va >> 12) & 0x1FF;
        let n = (512 - first).min(pages - done);
        let Some(t) = leaf_table(page_table_root, va, f) else { return done };
        for i in 0..n {
            // Volatile: one 8-byte store per entry, the hardware walker may read it.
            t.add(first + i).write_volatile(((phys + ((done + i) << 12)) as u64 & PHYS_ADDR_MASK) | f.bits());
        }
        done += n;
    }
    done
}

#[no_mangle]
pub unsafe extern "C" fn arch_unmap_page(page_table_root: usize, virt: usize) {
    unmap_4k(page_table_root, virt);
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
            if e & PageTableFlags::PRESENT.bits() == 0 { present = false; break; }
            t = mm::phys_to_virt((e & PHYS_ADDR_MASK) as usize) as *mut u64;
        }
        if present {
            for i in 0..n {
                // Volatile: one 8-byte store per entry, the hardware walker may read it.
                t.add(first + i).write_volatile(0);
                #[cfg(target_arch = "x86_64")]
                core::arch::asm!("invlpg [{a}]", a = in(reg) va + (i << 12), options(nostack));
            }
        }
        va += n << 12;
        left -= n;
    }
}

/// Stack guard pages inside the kernel image (`.bss` stacks): clear the 4 KiB
/// leaf of `va` and flush it on this CPU. False, and nothing changed, if the
/// page is not mapped by a genuine 4 KiB PTE (a 2 MiB / 1 GiB page cannot be
/// punched). Call before the other CPUs are up, or flush them afterwards.
#[no_mangle]
pub unsafe extern "C" fn arch_unmap_guard_page(root: usize, va: usize) -> bool {
    let mut t = mm::phys_to_virt(root) as *mut u64;
    for (lvl, sh) in [39usize, 30, 21, 12].into_iter().enumerate() {
        let ix = (va >> sh) & 0x1FF;
        let e = t.add(ix).read();
        if e & 1 == 0 { return false; }
        if lvl == 3 {
            t.add(ix).write(0);
            core::arch::asm!("invlpg [{a}]", a = in(reg) va, options(nostack));
            return true;
        }
        if lvl > 0 && e & (1 << 7) != 0 { return false; }
        t = mm::phys_to_virt((e & PHYS_ADDR_MASK) as usize) as *mut u64;
    }
    false
}

/// Raw leaf PTE for `va` (0 if any level is absent; huge pages returned as is).
#[no_mangle]
pub unsafe extern "C" fn arch_leaf_pte(root: usize, va: usize) -> u64 {
    let mut t = mm::phys_to_virt(root) as *const u64;
    for (lvl, sh) in [39usize, 30, 21, 12].into_iter().enumerate() {
        let e = t.add((va >> sh) & 0x1FF).read();
        if e & 1 == 0 { return 0; }
        if lvl == 3 || (lvl > 0 && e & (1 << 7) != 0) { return e; }
        t = mm::phys_to_virt((e & PHYS_ADDR_MASK) as usize) as *const u64;
    }
    0
}
