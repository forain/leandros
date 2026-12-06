use kvm::x86::vmcb::*;
use std::mem::{offset_of, size_of};

#[test]
fn sizes() {
    assert_eq!(size_of::<Vmcb>(), 4096);
    assert_eq!(size_of::<VmcbControl>(), 0x400);
    assert_eq!(size_of::<VmcbSave>(), 0xC00);
    assert_eq!(offset_of!(Vmcb, save), 0x400);
}

#[test]
fn apm_absolute_offsets() {
    // APM appendix B, absolute VMCB offsets.
    assert_eq!(offset_of!(Vmcb, control) + offset_of!(VmcbControl, exit_code), 0x70);
    assert_eq!(offset_of!(Vmcb, control) + offset_of!(VmcbControl, next_rip), 0xC8);
    assert_eq!(offset_of!(Vmcb, save) + offset_of!(VmcbSave, efer), 0x400 + 0xD0);
    assert_eq!(offset_of!(Vmcb, save) + offset_of!(VmcbSave, rip), 0x400 + 0x178);
    assert_eq!(offset_of!(Vmcb, save) + offset_of!(VmcbSave, rax), 0x400 + 0x1F8);
    assert_eq!(offset_of!(Vmcb, save) + offset_of!(VmcbSave, g_pat), 0x400 + 0x268);
    assert_eq!(offset_of!(Vmcb, save) + offset_of!(VmcbSave, spec_ctrl), 0x400 + 0x2E0);
}

#[test]
fn intercept_words_follow_exit_codes() {
    // word3 bit k <-> exit 0x60+k, word4 bit k <-> 0x80+k, word5 bit k <-> 0xA0+k.
    assert_eq!(w3::INTR, 1 << (exit::INTR - 0x60));
    assert_eq!(w3::CPUID, 1 << (exit::CPUID - 0x60));
    assert_eq!(w3::HLT, 1 << (exit::HLT - 0x60));
    assert_eq!(w3::IOIO_PROT, 1 << (exit::IOIO - 0x60));
    assert_eq!(w3::MSR_PROT, 1 << (exit::MSR - 0x60));
    assert_eq!(w3::SHUTDOWN, 1 << (exit::SHUTDOWN - 0x60));
    assert_eq!(w4::VMRUN, 1 << (exit::VMRUN - 0x80));
    assert_eq!(w4::CLGI, 1 << (exit::CLGI - 0x80));
    assert_eq!(w4::XSETBV, 1 << (exit::XSETBV - 0x80));
    assert_eq!(w4::EFER_WRITE, 1 << (exit::EFER_WRITE_TRAP - 0x80));
    assert_eq!(w5::INVPCID, 1 << (exit::INVPCID - 0xA0));
    assert_eq!(w5::BUS_LOCK, 1 << (exit::BUS_LOCK - 0xA0));
    assert_eq!(w5::IDLE_HLT, 1 << (exit::IDLE_HLT - 0xA0));
    assert_eq!(exit_cr_write(4), 0x14);
}

#[test]
fn intercept_accessors() {
    let mut v = Vmcb::zeroed();
    v.control.set_intercept(W3, w3::CPUID | w3::HLT);
    v.control.set_intercept(W4, w4::VMRUN);
    v.control.intercept_cr_write(3);
    v.control.intercept_dr_read(7);
    v.control.intercept_exception(14);
    assert_eq!(v.control.intercepts[W3], w3::CPUID | w3::HLT);
    assert!(v.control.intercepted(W4, w4::VMRUN));
    assert!(!v.control.intercepted(W4, w4::VMRUN | w4::VMLOAD));
    assert_eq!(v.control.intercepts[W_CR], 1 << 19);
    assert_eq!(v.control.intercepts[W_DR], 1 << 7);
    assert_eq!(v.control.intercepts[W_EXC], 1 << 14);
    v.control.clear_intercept(W3, w3::HLT);
    assert_eq!(v.control.intercepts[W3], w3::CPUID);
}

fn good() -> Vmcb {
    let mut v = Vmcb::zeroed();
    v.control.intercepts[W4] = w4::VMRUN;
    v.control.asid = 1;
    v.control.nested_ctl = NESTED_CTL_NP_ENABLE;
    v.control.nested_cr3 = 0x1000;
    v.save.efer = EFER_SVME;
    v.save.cr0 = CR0_PE;
    v
}
const NASID: u32 = 16;
const MAXPHYS: u32 = 48;

#[test]
fn check_accepts_a_sane_guest() {
    assert_eq!(check(&good(), MAXPHYS, NASID), Ok(()));
    // 64-bit mode.
    let mut v = good();
    v.save.efer |= EFER_LME | EFER_LMA;
    v.save.cr0 |= CR0_PG | CR0_PE;
    v.save.cr4 = CR4_PAE;
    v.save.cr3 = 0x2000;
    v.save.cs.attrib = kvm::x86::seg::ATTR_L | kvm::x86::seg::ATTR_P;
    assert_eq!(check(&v, MAXPHYS, NASID), Ok(()));
}

#[test]
fn invalid_state_table() {
    type F = fn(&mut Vmcb);
    let lm = |v: &mut Vmcb| { v.save.efer |= EFER_LME; v.save.cr0 |= CR0_PG | CR0_PE; v.save.cr4 = CR4_PAE; };
    let _ = lm;
    let cases: Vec<(&str, F, Invalid)> = vec![
        ("efer.svme clear", |v| v.save.efer = 0, Invalid::EferSvmeClear),
        ("efer reserved bit", |v| v.save.efer |= 1 << 9, Invalid::EferReserved),
        ("cr0 nw without cd", |v| v.save.cr0 |= CR0_NW, Invalid::Cr0CdNw),
        ("cr0 high", |v| v.save.cr0 |= 1 << 32, Invalid::Cr0High),
        ("cr4 high", |v| v.save.cr4 |= 1 << 40, Invalid::Cr4High),
        ("dr6 high", |v| v.save.dr6 = 1 << 33, Invalid::Dr6High),
        ("dr7 high", |v| v.save.dr7 = 1 << 33, Invalid::Dr7High),
        ("lme+pg without pae", |v| { v.save.efer |= EFER_LME; v.save.cr0 |= CR0_PG | CR0_PE; }, Invalid::LongModeNoPae),
        ("lme+pg without pe", |v| { v.save.efer |= EFER_LME; v.save.cr0 = CR0_PG; v.save.cr4 = CR4_PAE; }, Invalid::LongModeNoPe),
        ("cs.l and cs.d", |v| {
            v.save.efer |= EFER_LME; v.save.cr0 |= CR0_PG | CR0_PE; v.save.cr4 = CR4_PAE;
            v.save.cs.attrib = kvm::x86::seg::ATTR_L | kvm::x86::seg::ATTR_DB;
        }, Invalid::CsLAndD),
        ("cr3 above maxphys", |v| {
            v.save.efer |= EFER_LME; v.save.cr0 |= CR0_PG | CR0_PE; v.save.cr4 = CR4_PAE; v.save.cr3 = 1 << 50;
        }, Invalid::Cr3Reserved),
        ("vmrun not intercepted", |v| v.control.intercepts[W4] = 0, Invalid::VmrunNotIntercepted),
        ("asid 0", |v| v.control.asid = 0, Invalid::AsidZero),
        ("asid >= nasid", |v| v.control.asid = NASID, Invalid::AsidZero),
        ("npt cr3 above maxphys", |v| v.control.nested_cr3 = 1 << 49, Invalid::NptBadCr3),
        ("iopm unaligned", |v| v.control.iopm_base_pa = 0x1234, Invalid::IopmBad),
        ("msrpm above maxphys", |v| v.control.msrpm_base_pa = 1 << 60, Invalid::MsrpmBad),
        ("eventinj reserved type", |v| v.control.event_inj = (1 << 31) | (1 << 8) | 3, Invalid::EventInj),
        ("eventinj exception vector 40", |v| v.control.event_inj = (1 << 31) | (3 << 8) | 40, Invalid::EventInj),
    ];
    for (name, f, want) in cases {
        let mut v = good();
        f(&mut v);
        assert_eq!(check(&v, MAXPHYS, NASID), Err(want), "{name}");
    }
}

#[test]
fn nested_paging_off_ignores_nested_cr3() {
    let mut v = good();
    v.control.nested_ctl = 0;
    v.control.nested_cr3 = 1 << 60;
    assert_eq!(check(&v, MAXPHYS, NASID), Ok(()));
}
