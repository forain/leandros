//! Layout contract between `switch.s` and Rust, plus the `enter()` entry point.
//!
//! `enter()` runs one guest slice: it saves the host's callee-saved registers
//! and the EL2 state a guest run changes, loads the guest (`VcpuHw`) and erets.
//! On the next exception from the guest the `kvm_guest_vectors` table saves the
//! guest back into `VcpuHw`, restores the host and returns from `enter()` with
//! the syndrome in a `RawExit`.
//!
//! Requirements on the caller: running at EL2 with VHE (`hyp::vhe()`), on
//! SP_EL2 (SPSel = 1, the normal kernel state), IRQs/FIQs masked is not
//! required (DAIF is masked inside and restored on return). TPIDR_EL2 is
//! used as the switch-frame pointer while the guest runs and restored after.
//! FP/SIMD state is not switched here: the run loop swaps it once per
//! KVM_RUN (`fpsimd_save_live`/load) and the guest runs with CPTR FPEN=11.
//! The Spectre-BHB word is chosen per CPU (`bhb::current_word`) and passed in x2.

pub use kvm_hw::hw::*;

extern "C" {
    fn kvm_enter_raw(hw: *mut VcpuHw, out: *mut RawExit, bhb_word: u32);
}

/// Run the guest until the next exit.
///
/// # Safety
/// EL2/VHE host, SPSel=1, `hw.vttbr` must reference a valid stage-2 for the
/// VMID in its high bits, and `hw.hcr` must have TGE clear.
pub unsafe fn enter(hw: &mut VcpuHw) -> RawExit {
    let mut out = RawExit::default();
    // Choose on this CPU with interrupts masked so a migration cannot pair another core's word.
    let daif: u64;
    core::arch::asm!("mrs {}, daif", "msr daifset, #0xf", out(reg) daif, options(nomem, nostack));
    let w = super::bhb::current_word();
    kvm_enter_raw(hw, &mut out, w);
    core::arch::asm!("msr daif, {}", in(reg) daif, options(nomem, nostack));
    if out.kind == EXIT_PARK {
        panic!("kvm: world-switch fault esr={:#x} far={:#x} elr={:#x}", out.esr, out.far, hw.pc);
    }
    out
}
// The layout asserts of switch.s's hard-coded offsets live beside the definitions (kvm::hw).
