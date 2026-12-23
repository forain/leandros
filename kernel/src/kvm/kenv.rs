//! Kernel-service seam for the KVM body (modsplit2 K2). Every path from `kernel/src/kvm` (shared core + x86
//! backend) into the rest of the kernel goes through this file, so that K4/K5 can swap it for a kapi table
//! without touching the body. Under `drv-kvm` (=y) every function is an `#[inline(always)]` forward, so the
//! generated code is identical to the direct calls it replaced. Hooks and closures that cannot cross a module
//! boundary are flattened to plain fn pointers / context pointers here. Enforced by scripts/check-kvm-seam.sh.
use super::*;

// ---- sched ----
#[inline(always)] pub fn tgid_of(pid: u32) -> u32 { sched::tgid_of(pid) }
#[inline(always)] pub fn monotonic_ns() -> u64 { sched::monotonic_ns() }
/// At the rate of the counter, whatever adjtimex does.
#[inline(always)] pub fn monotonic_raw_ns() -> u64 { sched::monotonic_raw_ns() }
#[inline(always)] pub fn realtime_ns() -> u64 { sched::realtime_ns() }
#[inline(always)] pub fn preempt_check() { sched::preempt_check_vcpu() }
/// Linux `signal_pending()`: a deliverable signal, the exit of the thread group, or a group stop. A thread inside
/// [`must_finish`] is neither reaped nor stopped in place, so every wait and loop here has to end on all three.
#[inline(always)] pub fn signal_pending() -> bool { sched::signal::has_deliverable_signal() || sched::signal::stop_or_exit_pending() }
/// Linux `fatal_signal_pending()`: SIGKILL or the exit of the thread group. No lock while the thread has no signal work.
#[inline(always)] pub fn fatal_signal_pending() -> bool { sched::signal::fatal_signal_pending_fast() }
/// Root on the host (CAP_SYS_ADMIN outside any user namespace): /dev/kvm itself is open to every user.
#[inline(always)] pub fn host_admin() -> bool { sched::caps::host_capable(21) }
/// Begin / end a section that must run to its end: a kill of the group waits for it instead of throwing the kernel stack
/// away with the references and locks on it.
#[inline(always)] pub fn must_finish(on: bool) { if on { sched::ksync::must_finish_begin() } else { sched::ksync::must_finish_end() } }
#[inline(always)] pub unsafe fn cpu_id() -> usize { unsafe { sched::cpu_id() } }
#[inline(always)] pub fn set_vcpu_in_guest(in_guest: bool) {
    sched::set_current_vcpu_mode(if in_guest { sched::task::VCPU_IN_GUEST } else { sched::task::VCPU_OUTSIDE })
}
#[inline(always)] pub fn block_on_poll_prepare_masked(deadline_ns: u64, tag: u64) { sched::block_on_poll_prepare_masked(deadline_ns, tag) }
#[inline(always)] pub fn block_on_poll_commit() { sched::block_on_poll_commit() }
#[inline(always)] pub fn block_on_poll_cancel() { sched::block_on_poll_cancel() }
#[inline(always)] pub fn wake_poll_tagged(tag: u64) { sched::wake_poll_tagged(tag) }
#[inline(always)] pub fn yield_now(reason: &str) { sched::yield_now(reason) }
#[inline(always)] pub fn prefault_user_page(hva: usize, write: bool) -> bool { sched::prefault_user_page_for(hva, write) }
#[inline(always)] pub fn set_kick_hook(f: fn(usize)) { sched::set_kvm_kick_hook(f) }
#[inline(always)] pub fn irq_save() -> usize { sched::ksync::irq_save() }
#[inline(always)] pub fn irq_restore(flags: usize) { sched::ksync::irq_restore(flags) }
/// The `kvm.*=N` boot-cmdline line, if any.
#[inline(always)] pub fn boot_cmdline() -> Option<&'static str> { crate::boot_cmdline() }

// ---- address space (closures flattened) ----
/// Page-table root of the current address space (`None` = no address space).
#[inline(always)] pub fn as_root() -> Option<usize> { sched::with_current_address_space(|a| a.root()) }
#[inline(always)] pub fn as_id() -> Option<u64> { sched::with_current_address_space(|a| a.id) }

pub const PIN_OK: u8 = 0;
pub const PIN_BAD: u8 = 1;
/// Pin the user page at `hva` in the current address space and, with the address space still locked (so a
/// racing munmap/range-invalidate cannot slip between pin and stage-2 map), run `cb(ctx, pa)`. If
/// `mte_check` is set and the VMA does not allow MTE the result is `PIN_BAD` without calling `cb`.
/// `None` = no address space or the page is not present (caller prefaults and retries).
#[inline(always)]
pub fn pin_user_page_with(hva: usize, write: bool, mte_check: bool, cb: unsafe fn(*mut u8, usize) -> u8, ctx: *mut u8) -> Option<u8> {
    sched::with_current_address_space_mut(|as_| {
        if mte_check && as_.vma_mte_allowed(hva) == Some(false) { return Some(PIN_BAD); }
        let pa = as_.pin_user_page(hva, write)?;
        Some(unsafe { cb(ctx, pa) })
    }).flatten()
}
/// The same for the 2 MiB from `hva` on, for writing: `cb` gets the address of one block of memory with every page pinned.
/// `None` = there is no such block (the caller takes single pages) and nothing is pinned.
#[cfg(target_arch = "x86_64")]
#[inline(always)]
pub fn pin_user_block_with(hva: usize, cb: unsafe fn(*mut u8, usize) -> u8, ctx: *mut u8) -> Option<u8> {
    sched::pin_user_block_with(hva, |pa| unsafe { cb(ctx, pa) })
}
/// Map `frames` shared into the current address space (kvm_run / dirty-ring mmap). Returns
/// `(consumed, mapped_at)`: `consumed` = the references moved into the VMA path (caller must not drop them),
/// `mapped_at` = `Some(addr)` on success.
#[inline(always)]
pub fn map_shared_frames(virt: usize, len: usize, fixed: bool, place: MmapCand, frames: &[usize], pf: mm::paging::PageFlags) -> (bool, Option<usize>) {
    let mut consumed = false;
    let r = sched::with_current_address_space_mut(|as_| {
        let at = if fixed { as_.unmap_range(virt, len); virt } else { mmap_place(as_, virt, len, place)? };
        consumed = true;
        Some((as_.map_shared_frames(at, frames, pf), at))
    });
    (consumed, match r { Some(Some((true, at))) => Some(at), _ => None })
}

// ---- mm ----
#[inline(always)] pub fn phys_to_virt(pa: usize) -> usize { mm::phys_to_virt(pa) }
#[inline(always)] pub fn buddy_alloc(order: usize) -> Option<usize> { mm::buddy::alloc(order) }
#[inline(always)] pub fn buddy_free(pa: usize, order: usize) { mm::buddy::free(pa, order) }
#[inline(always)] pub fn pageref_inc(pa: usize) { mm::pageref::inc(pa) }
#[inline(always)] pub fn pageref_unref_or_free(pa: usize) { mm::pageref::unref_or_free(pa, 0); }
#[inline(always)] pub fn unpin_user_page(pa: usize) { mm::vmm::unpin_user_page(pa) }
#[inline(always)] pub fn set_range_invalidate_hook(f: mm::vmm::RangeInvalidateFn) { mm::vmm::set_range_invalidate_hook(f) }

// ---- ipc ----
#[inline(always)] pub fn port_create() -> Option<ipc::port::Port> { ipc::port::create(0) }
#[inline(always)] pub fn port_register_handler(port: ipc::port::Port, h: ipc::port::HandlerFn) -> bool { ipc::port::register_kernel_handler(port, h) }

// ---- x86 arch ----
#[cfg(target_arch = "x86_64")]
pub mod x86 {
    pub use arch_x86_64::kvm::svm;
    #[inline(always)] pub fn svm_raw() -> arch_x86_64::svm::Raw { arch_x86_64::svm::raw() }
    #[inline(always)] pub fn svm_selftest_counts() -> (u32, u32) { arch_x86_64::svm::selftest_counts() }
    #[inline(always)] pub fn caps() -> Option<svm::HostCaps> { svm::caps() }
    #[inline(always)] pub fn set_ibpb_exit(on: bool) { svm::set_ibpb_exit(on) }
    #[inline(always)] pub fn ibpb_exit() -> bool { svm::ibpb_exit() }
    #[inline(always)] pub fn ibpb_exit_count() -> u64 { svm::ibpb_exit_count() }
    #[inline(always)] pub fn kick(cpu: usize) { svm::kick(cpu) }
    #[inline(always)] pub fn arm_deadline(ns: u64) { arch_x86_64::timer::arm_deadline(ns) }
    /// The TSCs of all CPUs are one clock.
    #[inline(always)] pub fn tsc_coherent() -> bool { arch_x86_64::timer::tsc_coherent() }
    #[inline(always)]
    pub unsafe fn run(hw: &mut svm::HwVcpu, check: bool, abort: Option<&dyn Fn() -> bool>) -> Result<svm::RunOut, svm::RunErr> {
        unsafe { svm::run(hw, check, abort) }
    }
}

// ---- aarch64 arch ----
#[cfg(target_arch = "aarch64")]
pub mod a64 {
    use arch_aarch64::{gic, hyp, kvm as akvm};
    pub use arch_aarch64::kvm::vgic_hw::{V2Hw, V3Hw};
    pub const SGI_KVM_KICK: u32 = gic::SGI_KVM_KICK;
    pub const PPI_KVM_MAINT: u32 = gic::PPI_KVM_MAINT;

    // gic
    #[inline(always)] pub fn gic_is_v3() -> bool { gic::is_v3() }
    #[inline(always)] pub fn gic_register_handler(id: u32, f: fn()) { gic::register_handler(id, f) }
    #[inline(always)] pub fn gic_send_sgi(cpu: usize, id: u32) { gic::send_sgi(cpu, id) }
    #[inline(always)] pub fn gic_ppi_virt_timer_guest() -> u32 { gic::ppi_virt_timer_guest() }
    #[inline(always)] pub fn gic_ppi_set_enabled(id: u32, on: bool) { gic::ppi_set_enabled(id, on) }
    #[inline(always)] pub fn gic_gicd_base() -> usize { gic::gicd_base() }
    #[inline(always)] pub fn gic_gich_base() -> usize { gic::gich_base() }
    #[inline(always)] pub fn gic_gicv_base() -> usize { gic::gicv_base() }
    #[inline(always)] pub fn gic_maint_intid() -> u32 { gic::maint_intid() }
    /// Publish the GICv2 virtualization frames (GICH/GICV/maintenance INTID) found by discovery.
    #[inline(always)]
    pub fn gic_set_v2_frames(gich: usize, gicv: usize, maint: u32) {
        gic::set_platform(&gic::PlatformGic { gicd: 0, gicc: 0, gicr: &[], ppi_virt: 0, ppi_phys: 0, gich, gicv, maint })
    }
    /// GICv2 virtualization frames `(GICH, GICV, maintenance INTID)` from the device tree (shared with the module's kapi).
    #[inline(always)] pub fn gicv2_dt_frames() -> Option<(usize, usize, u32)> { crate::kvm_gicdt::gicv2_dt_frames() }
    // FP/SIMD register file <-> `buf` (q0-q31, fpsr, fpcr), asm in sched
    mod raw { extern "C" { pub fn fpsimd_save_live(buf: *mut u8); pub fn fpsimd_load_live(buf: *const u8); } }
    #[inline(always)] pub unsafe fn fpsimd_save_live(buf: *mut u8) { unsafe { raw::fpsimd_save_live(buf) } }
    #[inline(always)] pub unsafe fn fpsimd_load_live(buf: *const u8) { unsafe { raw::fpsimd_load_live(buf) } }
    // timer / hyp
    #[inline(always)] pub fn timer_freq() -> u64 { arch_aarch64::timer::freq() }
    #[inline(always)] pub fn timer_arm_deadline(ns: u64) { arch_aarch64::timer::arm_deadline(ns) }
    #[inline(always)] pub fn hyp_vhe() -> bool { hyp::vhe() }
    // world switch, tlb, bhb, vgic hardware
    #[inline(always)] pub unsafe fn enter(hw: &mut akvm::VcpuHw) -> akvm::RawExit { unsafe { akvm::enter(hw) } }
    #[inline(always)] pub unsafe fn tlbi_all() { unsafe { akvm::tlb::tlbi_all() } }
    #[inline(always)] pub unsafe fn tlbi_ipa(vttbr: u64, ipa: u64) { unsafe { akvm::tlb::tlbi_ipa(vttbr, ipa) } }
    #[inline(always)] pub unsafe fn tlbi_range(vttbr: u64, ipa: u64, len: u64) { unsafe { akvm::tlb::tlbi_range(vttbr, ipa, len) } }
    #[inline(always)] pub unsafe fn tlbi_vmid(vttbr: u64) { unsafe { akvm::tlb::tlbi_vmid(vttbr) } }
    #[inline(always)] pub unsafe fn tlbi_local_vcpu(vttbr: u64) { unsafe { akvm::tlb::tlbi_local_vcpu(vttbr) } }
    #[inline(always)] pub fn bhb_init() -> ::kvm::bhb::Mitigation { akvm::bhb::init() }
    #[inline(always)] pub fn gich_va() -> usize { akvm::vgic_hw::gich_va() }
    #[inline(always)] pub fn set_gich_va(va: usize) { akvm::vgic_hw::set_gich_va(va) }
    #[inline(always)] pub fn v3_vtr() -> u64 { akvm::vgic_hw::v3_vtr() }
    #[inline(always)] pub fn enable_v3_guest_access() { akvm::vgic_hw::enable_v3_guest_access() }
    #[inline(always)] pub fn restore_v3(st: &::kvm::hw::IchState) { akvm::vgic_hw::restore_v3(st) }
    #[inline(always)] pub fn save_v3(st: &mut ::kvm::hw::IchState) { akvm::vgic_hw::save_v3(st) }

    // mm / address space
    /// Map the GICH frame uncached.
    #[inline(always)] pub fn ioremap_uncached(pa: u64, len: usize) -> Option<usize> { mm::kva::ioremap(pa, len, mm::kva::CacheMode::Uncached) }
    /// Map the frame `pa` with the Tagged attribute (`None` = out of VA space).
    #[inline(always)] pub fn vmap_tagged(pa: u64) -> Option<usize> { mm::kva::vmap(&[pa], mm::kva::CacheMode::Tagged) }
    #[inline(always)] pub fn iounmap(va: usize) { mm::kva::iounmap(va); }
    #[inline(always)] pub fn mtetag_is_marked(pa: usize) -> bool { mm::mtetag::is_marked(pa) }
    #[inline(always)] pub fn mtetag_set_copy_hook(f: fn(usize, usize) -> bool) { mm::mtetag::set_copy_hook(f) }
    /// Run `write(ctx)` serialized with `mtetag_prepare` and mark the frame tagged when it succeeded.
    #[inline(always)] pub fn mtetag_set_tagged(pa: usize, write: fn(*mut u8) -> bool, ctx: *mut u8) -> bool { mm::mtetag::set_tagged(pa, || write(ctx)) }
    /// Run `clear(pa)` once for a frame not yet marked and mark it.
    #[inline(always)] pub fn mtetag_prepare(pa: usize, clear: fn(usize) -> bool) -> bool { mm::mtetag::prepare(pa, || clear(pa)) }
    /// Pin the page at `hva` in the current address space; `None` = no address space or page not present.
    #[inline(always)]
    pub fn pin_user_page(hva: usize, write: bool) -> Option<usize> {
        sched::with_current_address_space_mut(|as_| as_.pin_user_page(hva, write)).flatten()
    }
    /// Linux `kvm_vma_mte_allowed` over `[hva, hva+len)` in the current address space (holes not checked).
    #[inline(always)]
    pub fn vma_range_mte_allowed(hva: u64, len: u64) -> bool {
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
}
