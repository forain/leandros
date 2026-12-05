use kvm::inject::*;

#[test]
fn pan_from_span() {
    assert_eq!(exception_pstate(0, 0) & PSR_PAN, PSR_PAN);
    assert_eq!(exception_pstate(0, SCTLR_SPAN) & PSR_PAN, 0);
}

#[test]
fn ssbs_from_dssbs() {
    assert_eq!(exception_pstate(0, 0) & PSR_SSBS, 0);
    assert_eq!(exception_pstate(0, SCTLR_DSSBS) & PSR_SSBS, PSR_SSBS);
    // old SSBS never carries over
    assert_eq!(exception_pstate(PSR_SSBS, 0) & PSR_SSBS, 0);
}

#[test]
fn dit_kept_others_cleared() {
    assert_eq!(exception_pstate(PSR_DIT, SCTLR_SPAN) , PSR_MODE_EL1H | PSR_DAIF | PSR_DIT);
    // UAO(23), TCO(25), BTYPE(11:10), SS(21), NZCV dropped
    let old = (1 << 23) | (1 << 25) | (3 << 10) | (1 << 21) | (0xf << 28) | 0x5;
    assert_eq!(exception_pstate(old, SCTLR_SPAN), PSR_MODE_EL1H | PSR_DAIF);
}

#[test]
fn vectors_and_iabt() {
    assert_eq!(sync_vector_offset(0), 0x400);
    assert_eq!(sync_vector_offset(4), 0);
    assert_eq!(sync_vector_offset(5), 0x200);
    assert_eq!(iabt_esr(0), (0x20 << 26) | (1 << 25) | 0x10);
    assert_eq!(iabt_esr(5), (0x21 << 26) | (1 << 25) | 0x10);
}

#[test]
fn dabt_esr_ec_by_mode() {
    assert_eq!(dabt_esr(0), (0x24 << 26) | (1 << 25) | 0x10);
    assert_eq!(dabt_esr(5), (0x25 << 26) | (1 << 25) | 0x10);
}

#[test]
fn tco_set_on_entry_for_an_mte_guest_only() {
    assert_eq!(exception_pstate(0, SCTLR_SPAN) & PSR_TCO, 0);
    assert_eq!(exception_pstate_mte(0, SCTLR_SPAN, false) & PSR_TCO, 0);
    assert_eq!(exception_pstate_mte(0, SCTLR_SPAN, true), PSR_MODE_EL1H | PSR_DAIF | PSR_TCO);
}
