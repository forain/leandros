//! Spectre-BHB mitigation state for `kvm_exit_common` (switch.s). The choice is made per CPU at
//! first guest entry on each CPU (pure logic and per-CPU table in `kvm::bhb`); the packed word
//! is passed to `kvm_enter_raw` and stored in the switch frame.

use core::arch::asm;
use core::sync::atomic::{AtomicU32, Ordering};
use kvm_hw::bhb::{self, Mitigation};

static TABLE: bhb::PerCpu<{ crate::smp::MAX_CPUS }> = bhb::PerCpu::new();

/// SMCCC_VERSION >= 1.1 and SMCCC_ARCH_FEATURES(ARCH_WORKAROUND_3) == 0.
fn firmware_has_wa3() -> bool {
    const SMCCC_VERSION: u64 = 0x8000_0000;
    const SMCCC_ARCH_FEATURES: u64 = 0x8000_0001;
    const ARCH_WORKAROUND_3: u64 = 0x8000_3fff;
    unsafe {
        let v = crate::smp::psci_call(SMCCC_VERSION, 0, 0, 0);
        if v < 0x1_0001 { return false; }
        crate::smp::psci_call(SMCCC_ARCH_FEATURES, ARCH_WORKAROUND_3, 0, 0) == 0
    }
}

/// Select the mitigation for the CPU this runs on, from its own ID registers.
fn select_here() -> Mitigation {
    let (midr, isar2, pfr0, mmfr1): (u64, u64, u64, u64);
    unsafe {
        asm!("mrs {}, midr_el1", out(reg) midr, options(nomem, nostack));
        asm!("mrs {}, S3_0_C0_C6_2", out(reg) isar2, options(nomem, nostack)); // ID_AA64ISAR2_EL1
        asm!("mrs {}, id_aa64pfr0_el1", out(reg) pfr0, options(nomem, nostack));
        asm!("mrs {}, id_aa64mmfr1_el1", out(reg) mmfr1, options(nomem, nostack));
    }
    // Only ask firmware when the cheaper options are not available.
    let need_fw = !bhb::has_ecbhb(mmfr1) && bhb::csv2(pfr0) < 3 && !bhb::has_clrbhb(isar2)
        && bhb::loop_k(midr).is_none();
    bhb::select(midr, isar2, pfr0, mmfr1, need_fw && firmware_has_wa3())
}

/// Mitigation of the current CPU (chosen on first use there). Call with interrupts masked.
fn current() -> (Mitigation, bool) {
    let cpu = unsafe { crate::smp::arch_cpu_id() };
    TABLE.get(cpu, select_here)
}

/// Packed word for `kvm_enter_raw` for the current CPU. A CPU choosing for the first time
/// logs its choice when it differs from the BSP's (big.LITTLE).
pub fn current_word() -> u32 {
    let (m, first) = current();
    if first && unsafe { crate::smp::arch_cpu_id() } != 0 {
        let (bsp, _) = TABLE.get(0, select_here);
        if bsp != m { crate::uart::serial_print_str("[KVM] Spectre-BHB: secondary CPU differs from the BSP\n"); }
    }
    bhb::pack(m)
}

/// Select for the BSP at KVM init; returns it for logging.
pub fn init() -> Mitigation { current().0 }
