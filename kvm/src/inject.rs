//! Exception injection into an AArch64 guest EL1 (Linux `enter_exception64` / `inject_abt64`).

pub const PSR_MODE_EL1H: u64 = 0b0101;
pub const PSR_DAIF: u64 = 0xf << 6;
pub const PSR_SSBS: u64 = 1 << 12;
pub const PSR_PAN: u64 = 1 << 22;
pub const PSR_DIT: u64 = 1 << 24;
/// PSTATE.TCO (FEAT_MTE): set on every exception entry (Linux `enter_exception64` for an MTE VM).
pub const PSR_TCO: u64 = 1 << 25;
pub const SCTLR_SPAN: u64 = 1 << 23;
pub const SCTLR_DSSBS: u64 = 1 << 44;

pub const EC_IABT_LOWER: u64 = 0x20;
pub const EC_IABT_SAME: u64 = 0x21;
/// Synchronous external abort, not on a table walk.
pub const FSC_EXTABT: u64 = 0x10;
pub const ESR_IL: u64 = 1 << 25;

/// PSTATE the guest runs with after taking an exception to EL1h: all of DAIF masked, PAN set
/// when SCTLR_EL1.SPAN == 0, SSBS from SCTLR_EL1.DSSBS, DIT kept, everything else clear
/// (UAO, TCO, BTYPE, SS).
pub fn exception_pstate(old: u64, sctlr_el1: u64) -> u64 {
    exception_pstate_mte(old, sctlr_el1, false)
}

/// [`exception_pstate`] for a guest that may have MTE: PSTATE.TCO is set on exception entry (Linux
/// `kvm_has_mte(vcpu->kvm)`), so tag-checks stay off until the guest's handler clears it.
pub fn exception_pstate_mte(old: u64, sctlr_el1: u64, mte: bool) -> u64 {
    let mut p = PSR_MODE_EL1H | PSR_DAIF | (old & PSR_DIT);
    if sctlr_el1 & SCTLR_SPAN == 0 { p |= PSR_PAN; }
    if sctlr_el1 & SCTLR_DSSBS != 0 { p |= PSR_SSBS; }
    if mte { p |= PSR_TCO; }
    p
}

/// Vector offset for a synchronous exception from `old` PSTATE (current EL SP0 / SPx / lower EL).
pub fn sync_vector_offset(old: u64) -> u64 {
    if old & 0x10 != 0 { return 0x600; } // lower EL, AArch32
    match old & 0xf { 0 => 0x400, 4 => 0x000, _ => 0x200 }
}

/// ESR_EL1 for an instruction abort injected by the hypervisor.
pub fn iabt_esr(old: u64) -> u64 {
    let ec = if old & 0xf == 0 { EC_IABT_LOWER } else { EC_IABT_SAME };
    (ec << 26) | ESR_IL | FSC_EXTABT
}

pub const EC_DABT_LOWER: u64 = 0x24;
pub const EC_DABT_SAME: u64 = 0x25;

/// ESR_EL1 for a data abort injected by the hypervisor (Linux `kvm_inject_dabt`: synchronous external abort).
pub fn dabt_esr(old: u64) -> u64 {
    let ec = if old & 0xf == 0 { EC_DABT_LOWER } else { EC_DABT_SAME };
    (ec << 26) | ESR_IL | FSC_EXTABT
}
