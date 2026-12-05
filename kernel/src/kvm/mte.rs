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
//!   a re-pin after unmap draws a fresh frame whose tags are cleared), `KVM_ARM_MTE_COPY_TAGS`, the four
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
        let _g = self.slots_lock.lock();
        if (0..KVM_MAX_VCPUS as usize).any(|i| self.vcpu(i).is_some()) { return -22; }
        // Slots made earlier must already be MTE-capable.
        if !self.slots_mte_ok() { return -22; }
        self.mte.store(true, Ordering::Release);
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

    /// Before stage 2 maps frame `pa` at `ipa`: clear its allocation tags once (the frame is "initialised" until
    /// the mapping is dropped, `mte_forget`). The lock is held across the clear so a racing vCPU cannot map a
    /// page whose tags are still being wiped.
    pub(super) fn mte_prepare(&self, ipa: u64, pa: u64) -> bool {
        let (chunk, bit) = (ipa >> 21, ((ipa >> 12) & 511) as usize);
        let mut m = self.mte_init.lock();
        let e = m.entry(chunk).or_insert([0; 8]);
        if e[bit / 64] >> (bit % 64) & 1 != 0 { return true; }
        if !clear_page_tags(pa) { return false; }
        e[bit / 64] |= 1 << (bit % 64);
        true
    }

    /// The stage-2 mappings of `[ipa, ipa+len)` are gone: their frames may be replaced, so tags are redone.
    pub(super) fn mte_forget(&self, ipa: u64, len: u64) {
        if !self.mte() || len == 0 { return; }
        let mut m = self.mte_init.lock();
        let (first, last) = (ipa >> 12, (ipa + len - 1) >> 12);
        let (c0, c1) = (first >> 9, last >> 9);
        let keys: Vec<u64> = m.range(c0..=c1).map(|(k, _)| *k).collect();
        for k in keys {
            let lo = first.max(k << 9) - (k << 9);
            let hi = last.min((k << 9) + 511) - (k << 9);
            let e = m.get_mut(&k).unwrap();
            for b in lo..=hi { e[(b / 64) as usize] &= !(1u64 << (b % 64)); }
            if e.iter().all(|w| *w == 0) { m.remove(&k); }
        }
    }
}
