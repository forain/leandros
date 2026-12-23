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
//! * `KVM_ARM_MTE_COPY_TAGS` (VM fd, Linux `kvm_vm_ioctl_mte_copy_tags`): one tag byte per 16-byte granule
//!   between a userspace buffer and guest memory; `KVM_GET_REG_LIST` of such a VM lists the four registers.
//! * Tags follow a frame the host replaces (Linux `copy_highpage` -> `mte_copy_page_tags`): the CoW break in
//!   `mm::vmm` calls `mm::mtetag::copy_tags`, which copies the tags of a marked frame (`copy_frame_tags`) and marks
//!   the copy. A re-pin onto a different frame only happens after such a copy (or after the old frame was freed,
//!   when zero data and cleared tags are right), so the CoW hook covers it; there is no page migration/compaction.
use super::*;

/// ID_AA64PFR1_EL1.MTE >= 2: the host implements allocation tags (FEAT_MTE2 or later).
pub(in super::super) fn host_has_mte() -> bool {
    (arch::host_regs().id[4][1] >> 8) & 0xf >= 2
}

/// Set every tag of the frame `pa` to zero (STGM over the page through a Tagged alias).
fn clear_page_tags(pa: u64) -> bool {
    let Some(va) = kenv::a64::vmap_tagged(pa & !0xfff) else { return false };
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
    kenv::a64::iounmap(va);
    true
}

const GRANULES: usize = MTE_GRANULES_PER_PAGE;

/// Run `body` on the page `pa` mapped Tagged with SCTLR_EL2.ATA set and interrupts masked (as `clear_page_tags`).
fn with_tagged_page(pa: u64, body: impl FnOnce(u64)) -> bool {
    let Some(va) = kenv::a64::vmap_tagged(pa & !0xfff) else { return false };
    let (dsave, ssave): (u64, u64);
    unsafe {
        core::arch::asm!("mrs {}, daif", "msr daifset, #0xf", "mrs {}, sctlr_el2", out(reg) dsave, out(reg) ssave, options(nomem, nostack));
        core::arch::asm!("msr sctlr_el2, {}", "isb", in(reg) ssave | 1 << 43, options(nomem, nostack));
    }
    body(va as u64);
    unsafe {
        core::arch::asm!("dsb ish", "msr sctlr_el2, {}", "isb", "msr daif, {}", in(reg) ssave, in(reg) dsave, options(nomem, nostack));
    }
    kenv::a64::iounmap(va);
    true
}

/// The allocation tags of frame `pa`, one byte (0..15) per granule.
fn read_page_tags(pa: u64, out: &mut [u8; GRANULES]) -> bool {
    with_tagged_page(pa, |va| unsafe {
        core::arch::asm!(
            "2:",
            "mov x11, xzr",
            ".inst 0xd960012b", // ldg x11, [x9]
            "lsr x11, x11, #56",
            "and x11, x11, #15",
            "strb w11, [x10], #1",
            "add x9, x9, #16",
            "subs {n}, {n}, #1",
            "b.ne 2b",
            n = inout(reg) GRANULES => _, inout("x9") va => _, inout("x10") out.as_mut_ptr() => _, out("x11") _,
        );
    })
}

/// Set the allocation tags of frame `pa` from `tags` (low 4 bits of each byte).
/// Context of the flattened `mtetag_set_tagged` closure.
struct TagWrite<'a> { pa: u64, tags: &'a [u8; GRANULES] }
fn write_tags_cb(ctx: *mut u8) -> bool { let w = unsafe { &*(ctx as *const TagWrite) }; write_page_tags(w.pa, w.tags) }
fn clear_tags_cb(pa: usize) -> bool { clear_page_tags(pa as u64) }
fn write_page_tags(pa: u64, tags: &[u8; GRANULES]) -> bool {
    with_tagged_page(pa, |va| unsafe {
        core::arch::asm!(
            "2:",
            "ldrb w11, [x10], #1",
            "and x11, x11, #15",
            "lsl x11, x11, #56",
            ".inst 0xd920092b", // stg x11, [x9]
            "add x9, x9, #16",
            "subs {n}, {n}, #1",
            "b.ne 2b",
            n = inout(reg) GRANULES => _, inout("x9") va => _, inout("x10") tags.as_ptr() => _, out("x11") _,
        );
    })
}

/// `mm::mtetag` copy hook: the host replaced frame `src` by `dst` (CoW break); carry the allocation tags over.
fn copy_frame_tags(src: usize, dst: usize) -> bool {
    let mut tags = [0u8; GRANULES];
    read_page_tags(src as u64, &mut tags) && write_page_tags(dst as u64, &tags)
}

impl Vm {
    /// `KVM_ARM_MTE_COPY_TAGS` (Linux `kvm_vm_ioctl_mte_copy_tags`): bytes of guest memory covered, or -errno when
    /// nothing was copied.
    pub(in super::super) fn mte_copy_tags(&self, c: &KvmArmCopyMteTags) -> isize {
        if !self.mte() || c.reserved != [0; 2] || c.flags & !KVM_ARM_TAGS_FROM_GUEST != 0 { return -22; }
        if c.length & 0xfff != 0 || c.guest_ipa & 0xfff != 0 || c.length > i32::MAX as u64 { return -22; }
        let from_guest = c.flags & KVM_ARM_TAGS_FROM_GUEST != 0;
        let Some(_g) = self.slots_lock.lock_killable() else { return -4 };
        // Linux: writing tags under dirty logging would need the page marked dirty, refuse.
        if !from_guest && { let st = self.slots.lock(); (0..KVM_NR_MEMSLOTS as usize).any(|i| st.get(i).map_or(false, |s| s.logging())) } { return -16; }
        let mut tries = 0;
        let (mut ipa, mut left, mut user) = (c.guest_ipa, c.length, c.addr as usize);
        let mut ret = 0isize;
        let mut tags = [0u8; GRANULES];
        while left > 0 {
            kenv::preempt_check(); // up to 2 GiB of guest memory
            if left % (64 * 4096) == 0 && kenv::fatal_signal_pending() { ret = -4; break; }
            let Some((hva, _)) = self.slots.lock().gpa_to_hva(ipa) else { ret = -14; break };
            let Some(pa) = kenv::a64::pin_user_page(hva as usize, !from_guest) else {
                // The fault may read a file or wait for memory; the page may be gone again before the next pin.
                tries += 1;
                if tries >= 4 || !kenv::prefault_user_page(hva as usize, !from_guest) { ret = -14; break; }
                continue;
            };
            tries = 0;
            let ok = if from_guest {
                let ok = if kenv::a64::mtetag_is_marked(pa) { read_page_tags(pa as u64, &mut tags) } else { tags = [0; GRANULES]; true };
                ok && unsafe { ua::copy_to_user(user, tags.as_ptr(), GRANULES) } == 0
            } else if unsafe { ua::copy_from_user(tags.as_mut_ptr(), user, GRANULES) } != 0 {
                false
            } else {
                let mut w = TagWrite { pa: pa as u64, tags: &tags };
                kenv::a64::mtetag_set_tagged(pa, write_tags_cb, &mut w as *mut TagWrite as *mut u8)
            };
            kenv::unpin_user_page(pa);
            if !ok { ret = -14; break; }
            ipa += 4096;
            user += GRANULES;
            left -= 4096;
        }
        if left != c.length { (c.length - left) as isize } else { ret }
    }

    pub fn mte(&self) -> bool { self.mte.load(Ordering::Acquire) }

    /// `KVM_ENABLE_CAP(KVM_CAP_ARM_MTE)` (Linux `kvm_vm_ioctl_enable_cap`).
    pub(in super::super) fn enable_mte(&self, c: &KvmEnableCap) -> isize {
        if c.flags != 0 || !host_has_mte() { return -22; }
        let Some(_g) = self.slots_lock.lock_killable() else { return -4 };
        // Slots made earlier must already be MTE-capable. Before `vcpus` is taken: the check waits for the address space,
        // which must not happen under a spin lock. No slot can appear until slots_lock is free again, and then
        // `set_memory_region` sees `mte`.
        if !self.slots_mte_ok() { return -22; }
        // `vcpus` is held to the store: `vcpu::create` re-reads `mte` under it, so a vCPU cannot be created with a stale
        // `en` (Linux: kvm->lock + created_vcpus).
        let t = self.vcpus.lock();
        if t.iter().any(|w| w.as_ref().map_or(false, |w| w.strong_count() > 0)) { return -22; }
        kenv::a64::mtetag_set_copy_hook(copy_frame_tags);
        self.mte.store(true, Ordering::Release);
        drop(t);
        0
    }

    /// Every existing memslot is backed by MTE-capable host memory. The caller holds slots_lock, so the slots stay as they
    /// are; `slots` itself must not be held while the address space is taken, since the invalidate hook runs with the
    /// address space held and takes `slots`.
    pub(in super::super) fn slots_mte_ok(&self) -> bool {
        (0..KVM_NR_MEMSLOTS as usize).all(|i| {
            let s = self.slots.lock().get(i);
            s.map_or(true, |s| Self::range_mte_ok(s.hva, s.size))
        })
    }

    /// Linux `kvm_vma_mte_allowed` over `[hva, hva+len)`: anonymous and shmem VMAs only (holes are not checked).
    pub(in super::super) fn range_mte_ok(hva: u64, len: u64) -> bool {
        kenv::a64::vma_range_mte_allowed(hva, len)
    }

    /// Before stage 2 maps frame `pa`: clear its allocation tags once (`mm::mtetag`, Linux `PG_mte_tagged`). The
    /// mark belongs to the physical frame, so unmapping and re-pinning the same frame keeps the guest's tags;
    /// it is dropped only when the frame is freed. A racing vCPU cannot map a half-cleared page (`PREP` lock).
    pub(in super::super) fn mte_prepare(&self, pa: u64) -> bool {
        kenv::a64::mtetag_prepare(pa as usize, clear_tags_cb)
    }
}
