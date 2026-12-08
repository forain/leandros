//! aarch64 backend: EL2/VHE host, stage 2 (VMID/VTTBR/VTCR), vGIC, KVM_RUN. Moved unchanged from the
//! former flat `kvm/` files; the neutral core reaches it only through the items exported here.
use super::*;

mod arch;
pub type S2Fmt = ::kvm::s2::Arm64S2;
mod kick;
mod mte;
mod run;
mod timer;
mod vgicdev;
mod vmarch;

pub(super) use run::RunState;
pub(super) use vmarch::VmArch;

/// This backend can create VMs.
pub(super) const HAS_VM: bool = true;

/// Host IPA limit: min(ID_AA64MMFR0_EL1.PARange, 44).
pub(crate) fn parange() -> u64 {
    let r: u64;
    unsafe { core::arch::asm!("mrs {}, id_aa64mmfr0_el1", out(reg) r, options(nomem, nostack)); }
    r & 0xf
}

pub(crate) fn ipa_max_bits() -> u32 {
    let pa = match parange() { 0 => 32, 1 => 36, 2 => 40, 3 => 42, 4 => 44, _ => 48 };
    pa.min(44)
}

/// Arch-specific KVM_CHECK_EXTENSION answers (None = the neutral table decides).
pub(super) fn check_extension(c: u32) -> Option<i32> {
    if c == cap::KVM_CAP_ARM_MTE { return Some(mte::host_has_mte() as i32); }
    None
}

/// GICv2 host: find GICH/GICV/maintenance (ACPI MADT already filled `gic::*_base`; else the DT
/// GIC node's `reg` entries 3/4 and `interrupts`), map GICH and publish it to the vGIC code.
/// Leaves the v2 vGIC unoffered (`gich_va() == 0`) when anything is missing.
fn gicv2_discover() {
    use arch_aarch64::gic;
    if gic::is_v3() { return; }
    if gic::gich_base() == 0 {
        let mut found: Option<(usize, usize, u32)> = None;
        unsafe {
            boot::device_tree::for_each_compatible(&mut |n| {
                let c = n.compat;
                let is_gic = c.split(|&b| b == 0).any(|x| x == b"arm,gic-400" || x == b"arm,cortex-a15-gic" || x == b"arm,cortex-a7-gic");
                if found.is_some() || !is_gic || n.regs_n < 4 { return; }
                let mut maint = 0u32;
                if n.interrupts.len() >= 12 {
                    let w = |i: usize| u32::from_be_bytes([n.interrupts[i], n.interrupts[i + 1], n.interrupts[i + 2], n.interrupts[i + 3]]);
                    maint = match w(0) { 1 => 16 + w(4), 0 => 32 + w(4), _ => 0 };
                }
                found = Some((n.regs[2].0 as usize, n.regs[3].0 as usize, maint));
            });
        }
        if let Some((h, v, m)) = found {
            gic::set_platform(&gic::PlatformGic { gicd: 0, gicc: 0, gicr: &[], ppi_virt: 0, ppi_phys: 0, gich: h, gicv: v, maint: m });
        } else if cfg!(feature = "rpi5") {
            // Standard GIC-400 layout when the firmware DT omits the virtualization frames.
            let d = gic::gicd_base();
            gic::set_platform(&gic::PlatformGic { gicd: 0, gicc: 0, gicr: &[], ppi_virt: 0, ppi_phys: 0, gich: d + 0x3000, gicv: d + 0x5000, maint: 25 });
        }
    }
    let (h, v, m) = (gic::gich_base(), gic::gicv_base(), gic::maint_intid());
    if h == 0 || v == 0 { return; }
    if m != 0 && m != gic::PPI_KVM_MAINT {
        serial_print_str("[KVM] GICv2: unexpected maintenance INTID, v2 vGIC off\n");
        return;
    }
    let Some(va) = mm::kva::ioremap(h as u64, 0x1000, mm::kva::CacheMode::Uncached) else { return };
    arch_aarch64::kvm::vgic_hw::set_gich_va(va);
    serial_print_str(&alloc::format!("[KVM] GICv2 vGIC: GICH={:#x} GICV={:#x} maint={}\n", h, v, m));
}

/// /dev/kvm exists only on a VHE host (kernel at EL2, E2H=1).
/// Nothing to report before the host check on arm64.
pub(super) fn early() {}
pub(super) fn host_ready() -> bool { arch_aarch64::hyp::vhe() }

pub(super) fn install_backends() {
    set_arch_backend(&arch::BACKEND);
    set_vgic_backend(&vgicdev::BACKEND);
    gicv2_discover();
    set_run_fn(run::run);
    set_kick_fn(kick::kick);
    kick::init();
}

pub(super) fn post_init() { log_bhb(arch_aarch64::kvm::bhb::init()); }

/// Clean+invalidate a frame to the PoC: a guest with its MMU off reads non-cacheable.
pub(super) fn clean_to_poc(pa: usize) {
    fn dcache_line() -> usize {
        let ctr: u64;
        unsafe { core::arch::asm!("mrs {}, ctr_el0", out(reg) ctr, options(nomem, nostack)); }
        4usize << ((ctr >> 16) & 0xf)
    }
    let (va, line) = (mm::phys_to_virt(pa), dcache_line());
    let mut p = va;
    while p < va + 4096 {
        unsafe { core::arch::asm!("dc civac, {}", in(reg) p, options(nostack)); }
        p += line;
    }
    unsafe { core::arch::asm!("dsb ish", options(nostack)); }
}

pub(super) fn sync_icache() {
    unsafe { core::arch::asm!("dsb ish", "ic ialluis", "dsb ish", "isb", options(nostack)); }
}

/// A frame of the host's GICV (GICv2 vGIC CPU interface) that stage 2 maps as Device memory: not a pinned page.
pub(super) fn is_gicv_pa(pa: u64) -> bool {
    let b = arch_aarch64::gic::gicv_base() as u64;
    b != 0 && pa >= b && pa < b + vm::GICV_SIZE
}

fn log_bhb(m: ::kvm::bhb::Mitigation) {
    use ::kvm::bhb::Mitigation as M;
    serial_print_str(match m {
        M::None => "[KVM] Spectre-BHB: not affected (CSV2=3/ECBHB)\n",
        M::Clrbhb => "[KVM] Spectre-BHB: CLRBHB on guest exit\n",
        M::Loop(24) => "[KVM] Spectre-BHB: branch loop k=24 on guest exit\n",
        M::Loop(32) => "[KVM] Spectre-BHB: branch loop k=32 on guest exit\n",
        M::Loop(_) => "[KVM] Spectre-BHB: branch loop on guest exit\n",
        M::Smc => "[KVM] Spectre-BHB: SMCCC_ARCH_WORKAROUND_3 on guest exit\n",
        M::Unmitigated => "[KVM] Spectre-BHB: WARNING affected core, no mitigation available\n",
    });
}
pub(super) fn mmap_size() -> usize { KVM_VCPU_MMAP_SIZE }
