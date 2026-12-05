//! Guest MTE (`KVM_CAP_ARM_MTE`, FEAT_MTE2/3), Linux semantics.
//!
//! * `KVM_ENABLE_CAP(KVM_CAP_ARM_MTE)` on the VM fd, before any vCPU exists (EINVAL otherwise, or on a host
//!   without MTE, or with flags set). `KVM_CHECK_EXTENSION` reports 1 only on a host with MTE.
//! * A vCPU of such a VM runs with HCR_EL2.ATA=1 (the MTE registers and tag instructions stop trapping),
//!   sees ID_AA64PFR1_EL1.MTE, has GCR_EL1/RGSR_EL1/TFSR_EL1/TFSRE0_EL1 switched (`switch.s`, ONE_REGs in
//!   `kvm::sysreg`) and PSTATE.TCO set on every injected exception (`kvm::inject`).
//! * Allocation tags live in the physical memory (hardware tag RAM), so a pinned frame keeps the guest's tags.
//!   Like Linux (`sanitise_mte_tags`) a frame is stripped of stale tags once before the guest first sees it;
//!   the host needs the MTE *Tagged* attribute for that (an alias mapped with MAIR index 4, `CacheMode::Tagged`)
//!   and SCTLR_EL2.ATA while the tag stores run. The backing of a slot must be anonymous or tmpfs/memfd memory
//!   (Linux: `VM_MTE_ALLOWED`): a file-backed slot is EINVAL at `KVM_SET_USER_MEMORY_REGION` and a bad fault
//!   later.
//! * Not done (see TODO.md): the tags do not follow a frame the host copies or migrates (CoW after fork,
//!   a re-pin that draws a different frame gets it cleared), `KVM_ARM_MTE_COPY_TAGS`, the four
//!   registers in `KVM_GET_REG_LIST`.
use super::*;

/// ID_AA64PFR1_EL1.MTE >= 2: the host implements allocation tags (FEAT_MTE2 or later).
pub(super) fn host_has_mte() -> bool {
    (arch::host_regs().id[4][1] >> 8) & 0xf >= 2
}

/// Set every tag of the frame `pa` to zero (STGM over the page through a Tagged alias).
fn clear_page_tags(pa: u64) -> bool {
    use mm::kva::{iounmap, vmap, CacheMode};
    let Some(va) = vmap(&[pa & !0xfff], CacheMode::Tagged) else { return false };
    let gmid: u64;
    unsafe { core::arch::asm!("mrs {}, S3_1_C0_C0_4", out(reg) gmid, options(nomem, nostack)); }
    let bs = 4u64 << (gmid & 0xf); // GMID_EL1.BS: log2 of the STGM block in words
    unsafe {
        core::arch::asm!(
            "mrs {dsave}, daif",
            "msr daifset, #0xf",
            "mrs {ssave}, sctlr_el2",
            "orr {tmp}, {ssave}, {ata}",
            "msr sctlr_el2, {tmp}",
            "isb",
            "mov x9, {va}",
            "add x10, x9, #4096",
            "2:",
            ".inst 0xd9a0013f", // stgm xzr, [x9]
            "add x9, x9, {bs}",
            "cmp x9, x10",
            "b.lo 2b",
            "dsb ish",
            "msr sctlr_el2, {ssave}",
            "isb",
            "msr daif, {dsave}",
            va = in(reg) va as u64, bs = in(reg) bs, ata = in(reg) 1u64 << 43,
            dsave = out(reg) _, ssave = out(reg) _, tmp = out(reg) _,
            out("x9") _, out("x10") _,
        );
    }
    iounmap(va);
    true
}

impl Vm {
    pub fn mte(&self) -> bool { self.mte.load(Ordering::Acquire) }

    /// `KVM_ENABLE_CAP(KVM_CAP_ARM_MTE)` (Linux `kvm_vm_ioctl_enable_cap`).
    pub(super) fn enable_mte(&self, c: &KvmEnableCap) -> isize {
        if c.flags != 0 || !host_has_mte() { return -22; }
        // Lock order: slots_lock -> vcpus -> (slots, address space). No holder of the address-space lock (the
        // fault path, the mm invalidate hook) ever takes slots_lock, so there is no inversion with the
        // `range_mte_ok` walk below. `vcpus` is held to the store: `vcpu::create` re-reads `mte` under it, so a
        // vCPU cannot be created with a stale `en` (Linux: kvm->lock + created_vcpus).
        let _g = self.slots_lock.lock();
        let t = self.vcpus.lock();
        if t.iter().any(|w| w.as_ref().map_or(false, |w| w.strong_count() > 0)) { return -22; }
        // Slots made earlier must already be MTE-capable.
        if !self.slots_mte_ok() { return -22; }
        self.mte.store(true, Ordering::Release);
        drop(t);
        0
    }

    /// Every existing memslot is backed by MTE-capable host memory.
    pub(super) fn slots_mte_ok(&self) -> bool {
        let st = self.slots.lock();
        (0..KVM_NR_MEMSLOTS as usize).all(|i| match st.get(i) {
            Some(s) => Self::range_mte_ok(s.hva, s.size),
            None => true,
        })
    }

    /// Linux `kvm_vma_mte_allowed` over `[hva, hva+len)`: anonymous and shmem VMAs only (holes are not checked).
    pub(super) fn range_mte_ok(hva: u64, len: u64) -> bool {
        let end = hva.saturating_add(len);
        sched::with_current_address_space_mut(|as_| {
            let mut p = hva as usize;
            while (p as u64) < end {
                match as_.vma_mte_allowed(p) {
                    Some(true) => {}
                    Some(false) => return false,
                    None => return true,
                }
                p = as_.vma_end(p).unwrap_or(usize::MAX);
            }
            true
        }).unwrap_or(true)
    }

    /// Before stage 2 maps frame `pa`: clear its allocation tags once (`mm::mtetag`, Linux `PG_mte_tagged`). The
    /// mark belongs to the physical frame, so unmapping and re-pinning the same frame keeps the guest's tags;
    /// it is dropped only when the frame is freed. A racing vCPU cannot map a half-cleared page (`PREP` lock).
    pub(super) fn mte_prepare(&self, pa: u64) -> bool {
        mm::mtetag::prepare(pa as usize, || clear_page_tags(pa))
    }
}
