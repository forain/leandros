//! Spectre-BHB mitigation state for `kvm_exit_common` (switch.s). The choice is made once at
//! boot by `init` (pure logic in `kvm::bhb`); until then the A76 branch loop (k=24) is active.

use core::arch::asm;
use core::sync::atomic::{AtomicU32, Ordering};
use kvm_hw::bhb::{self, Mitigation};

#[no_mangle]
pub static kvm_bhb_mode: AtomicU32 = AtomicU32::new(bhb::MODE_LOOP);
#[no_mangle]
pub static kvm_bhb_k: AtomicU32 = AtomicU32::new(24);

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

/// Select and publish the mitigation for this host; returns it for logging.
pub fn init() -> Mitigation {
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
    let m = bhb::select(midr, isar2, pfr0, mmfr1, need_fw && firmware_has_wa3());
    kvm_bhb_k.store(m.loop_k().max(1), Ordering::Relaxed);
    kvm_bhb_mode.store(m.mode(), Ordering::Release);
    m
}
