// MSR model: index/feature lists and every golden QEMU SET_MSRS entry against the Linux KVM goldens
// (tests/golden/kvm-x86/zen4), plus the validation rules of the software-backed MSRs.
use kvm::x86::cpuid::{supported_cpuid, Opts};
use kvm::x86::msr::*;
use std::collections::{BTreeMap, BTreeSet};

fn golden(name: &str) -> String {
    let p = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/golden/kvm-x86/zen4").join(name);
    std::fs::read_to_string(&p).unwrap_or_else(|e| panic!("{p:?}: {e}"))
}

fn host_cpuid() -> BTreeMap<(u32, u32), [u32; 4]> {
    let mut m = BTreeMap::new();
    for l in golden("host-cpuid-raw.txt").lines() {
        let Some((h, r)) = l.split_once(':') else { continue };
        let h: Vec<&str> = h.split_whitespace().collect();
        if h.len() != 3 || h[0] != "raw" { continue }
        let r: Vec<u32> = r.split_whitespace().map(|f| u32::from_str_radix(f.split('=').nth(1).unwrap(), 16).unwrap()).collect();
        m.insert((u32::from_str_radix(h[1], 16).unwrap(), u32::from_str_radix(h[2], 16).unwrap()), [r[0], r[1], r[2], r[3]]);
    }
    m
}

fn features() -> MsrFeatures {
    let h = host_cpuid();
    let t = supported_cpuid(&|f, i| h.get(&(f, i)).cloned().unwrap_or([0; 4]), &Opts::default());
    MsrFeatures::from_cpuid(&t)
}

const HOST: HostMsrs = HostMsrs { patch_level: 0x0a60_120a, osvw_length: 3, osvw_status: 0 };

fn index_golden() -> BTreeSet<u32> {
    golden("kvm-msr-index-list.txt").lines().filter_map(|l| l.strip_prefix("msr ")).map(|x| u32::from_str_radix(x.trim(), 16).unwrap()).collect()
}

/// Why an MSR of Linux's list/SET_MSRS is not offered. None = it must be offered.
fn hidden_reason(m: u32) -> Option<&'static str> {
    Some(match m {
        0x1a0 => "IA32_MISC_ENABLE: Intel only",
        0x34 => "MSR_SMI_COUNT: no SMM (D5)",
        0x9e => "IA32_SMBASE: no SMM (D5)",
        0xce | 0x140 | 0x345 | 0x1fc => "Intel-only MSR (PLATFORM_INFO / MISC_FEATURES_ENABLES / PERF_CAPABILITIES / POWER_CTL)",
        0x1db..=0x1de => "LBR stack MSRs: LBR virtualisation not offered",
        0xda0 | 0x6a0..=0x6a8 => "XSS / CET MSRs: XSAVES and CET hidden (D5)",
        0xc000_0104 => "TSC_RATIO: TSC scaling is never used (D5), CPUID TscRateMsr hidden with SVM",
        0xc001_0117 => "VM_HSAVE_PA: SVM hidden, no nested SVM (D5)",
        0x4000_0000..=0x4000_01ff => "Hyper-V synthetic MSRs: no Hyper-V enlightenments (D5)",
        0x4b56_4d02..=0x4b56_4d07 => "KVM PV async-PF/steal/EOI/poll MSRs: all PV features except clocksource hidden (D5)",
        _ => return None,
    })
}

#[test]
fn index_list_is_a_subset_of_linuxs_and_every_gap_has_a_reason() {
    let o: BTreeSet<u32> = msr_index_list(&IndexOpts { lapic_in_kernel: true, virt_ssbd: true }).into_iter().collect();
    let g = index_golden();
    assert_eq!(g.len(), 104);
    let extra: Vec<u32> = o.difference(&g).cloned().collect();
    assert!(extra.is_empty(), "offered but not in Linux's list: {extra:x?}");
    for m in g.difference(&o) {
        assert!(hidden_reason(*m).is_some(), "{m:#x} is in Linux's index list, we do not offer it, and no reason is recorded");
    }
    for m in &o { assert!(hidden_reason(*m).is_none(), "{m:#x} is both offered and hidden"); }
    let no_lapic = msr_index_list(&IndexOpts { lapic_in_kernel: false, virt_ssbd: true });
    assert!(!no_lapic.contains(&MSR_TSC_DEADLINE) && msr_index_list(&IndexOpts { lapic_in_kernel: true, virt_ssbd: true }).contains(&MSR_TSC_DEADLINE));
    let mut s = msr_index_list(&IndexOpts { lapic_in_kernel: true, virt_ssbd: true });
    s.dedup();
    assert_eq!(s.len(), o.len(), "no duplicates");
}

#[test]
fn feature_list_and_values() {
    let g = golden("kvm-msr-feature-list.txt");
    let mut gold = BTreeMap::new();
    for l in g.lines().filter_map(|l| l.strip_prefix("featmsr ")) {
        let (m, v) = l.split_once(" = ").unwrap();
        gold.insert(u32::from_str_radix(m, 16).unwrap(), u64::from_str_radix(v, 16).unwrap());
    }
    assert_eq!(gold.len(), 5);
    let host = HostMsrs { patch_level: gold[&0x8b], ..HOST };
    for m in msr_feature_list() {
        let ours = feature_msr(m, &host).unwrap();
        let want = gold[&m];
        match m {
            MSR_ARCH_CAPABILITIES => {
                // Linux also claims bits 26, 27 and 62; we claim only the four bits that hold on every SVM host.
                assert_eq!(ours ^ want, 0x4000_0000_0c00_0000);
            }
            _ => assert_eq!(ours, want, "{m:#x}"),
        }
    }
    for m in gold.keys() {
        assert!(msr_feature_list().contains(m) || matches!(*m, 0xce | 0x345), "{m:#x} dropped without a reason (PLATFORM_INFO/PERF_CAPABILITIES are Intel-only)");
    }
    assert_eq!(feature_msr(0x1234, &host), None);
}

/// Every (msr, value) QEMU 11.1.3 puts with KVM_SET_MSRS in the golden traces.
fn qemu_set_msrs() -> Vec<(u32, u64)> {
    let mut v = Vec::new();
    for f in ["qemu-ioctl/default.txt", "qemu-ioctl/split.txt"] {
        for l in golden(f).lines().filter(|l| l.contains("KVM_SET_MSRS")) {
            for t in l.split_whitespace().filter(|t| t.starts_with("0x") && t.contains('=')) {
                let (m, val) = t.split_once('=').unwrap();
                v.push((u32::from_str_radix(&m[2..], 16).unwrap(), u64::from_str_radix(val.trim_start_matches("0x"), 16).unwrap()));
            }
        }
    }
    v.sort();
    v.dedup();
    v
}

#[test]
fn every_golden_set_msrs_entry_is_accepted_or_has_a_hide_reason() {
    let f = features();
    let mut file = MsrFile::new(&HOST);
    let set = qemu_set_msrs();
    assert!(set.len() > 130);
    let (mut ok, mut hidden) = (0, 0);
    for (m, v) in set {
        match hidden_reason(m) {
            Some(_) => {
                // Not offered: a stray write is #GP, not silently swallowed.
                assert_eq!(file.write(m, v, true, &f), Err(MsrErr::Gp), "{m:#x}");
                hidden += 1;
            }
            None => {
                match file.write(m, v, true, &f) {
                    Ok(_) => {}
                    Err(MsrErr::Elsewhere(_)) => {} // VMCB/LAPIC/clock: the backend takes it
                    Err(MsrErr::Gp) => panic!("host-initiated write {m:#x}={v:#x} faulted"),
                }
                ok += 1;
            }
        }
    }
    assert!(ok > 100 && hidden > 15, "{ok} accepted, {hidden} hidden");
}

#[test]
fn every_offered_msr_is_readable_and_writable_somewhere() {
    let f = features();
    let mut file = MsrFile::new(&HOST);
    for m in msr_index_list(&IndexOpts { lapic_in_kernel: true, virt_ssbd: true }) {
        match file.read(m, &f) {
            Ok(_) | Err(MsrErr::Elsewhere(_)) => {}
            Err(MsrErr::Gp) => panic!("offered MSR {m:#x} reads as #GP"),
        }
        match file.write(m, file.read(m, &f).unwrap_or(0), true, &f) {
            Ok(_) | Err(MsrErr::Elsewhere(_)) => {}
            Err(MsrErr::Gp) => panic!("offered MSR {m:#x} write-back faults"),
        }
    }
}

#[test]
fn unknown_msrs_fault() {
    let f = features();
    let mut file = MsrFile::new(&HOST);
    for m in [0x0, 0x1c, 0x79, 0x1a0, 0x3a, 0xc000_0105, 0xc001_0114, 0xc001_0117, 0x4000_0100, 0x4b56_4d02, 0xdead_beef, 0x2000, 0x600] {
        assert_eq!(file.read(m, &f), Err(MsrErr::Gp), "{m:#x}");
        assert_eq!(file.write(m, 0, false, &f), Err(MsrErr::Gp), "{m:#x}");
        assert_eq!(file.write(m, 0, true, &f), Err(MsrErr::Gp), "{m:#x}");
    }
}

#[test]
fn routes() {
    assert_eq!(route(MSR_EFER), Some(Route::Efer));
    assert_eq!(route(MSR_PAT), Some(Route::Pat));
    assert_eq!(route(MSR_LSTAR), Some(Route::Vmcb));
    assert_eq!(route(0x1b), Some(Route::ApicBase));
    assert_eq!(route(0x80b), Some(Route::X2Apic));
    assert_eq!(route(0x900), None);
    assert_eq!(route(MSR_TSC_DEADLINE), Some(Route::TscDeadline));
    assert_eq!(route(0x4b56_4d01), Some(Route::PvClock));
    let f = features();
    let mut file = MsrFile::new(&HOST);
    assert_eq!(file.read(MSR_EFER, &f), Err(MsrErr::Elsewhere(Route::Efer)));
    assert_eq!(file.write(0x808, 0, false, &f), Err(MsrErr::Elsewhere(Route::X2Apic)));
}

#[test]
fn pat_validation() {
    assert!(validate_pat(PAT_RESET));
    assert!(validate_pat(0x0007_0106_0007_0106));
    for bad in [0x02u64, 0x03, 0x08, 0xff, 0x0200] {
        assert!(!validate_pat(bad), "{bad:#x}");
        assert!(!validate_pat(bad << 40));
    }
    assert!(validate_pat(0));
}

#[test]
fn efer_validation() {
    let f = features();
    assert!(f.nx && f.lm && f.ffxsr);
    let base = EFER_SCE | EFER_NXE;
    // reserved: SVME, LMSLE, TCE, AIBRSE, UAIE
    for bit in [12u32, 13, 15, 21, 20, 63] {
        assert_eq!(validate_efer(base | (1 << bit), base, false, false, &f), None, "bit {bit}");
        assert_eq!(validate_efer(base | (1 << bit), base, false, true, &f), None, "host bit {bit}");
    }
    assert_eq!(validate_efer(base | EFER_LME, base, false, false, &f), Some(base | EFER_LME));
    // LME cannot change while paging is on
    assert_eq!(validate_efer(base | EFER_LME, base, true, false, &f), None);
    assert_eq!(validate_efer(base, base | EFER_LME | EFER_LMA, true, false, &f), None);
    // LMA is hardware's: guest writes keep the old value, host writes set it
    assert_eq!(validate_efer(base | EFER_LME | EFER_LMA, base | EFER_LME, false, false, &f), Some(base | EFER_LME));
    assert_eq!(validate_efer(base | EFER_LME, base | EFER_LME | EFER_LMA, true, false, &f), Some(base | EFER_LME | EFER_LMA));
    assert_eq!(validate_efer(base | EFER_LME | EFER_LMA, 0, true, true, &f), Some(base | EFER_LME | EFER_LMA));
    // features gate the bits
    let nof = MsrFeatures { nx: false, ffxsr: false, lm: false, ..f };
    assert_eq!(validate_efer(EFER_NXE, 0, false, false, &nof), None);
    assert_eq!(validate_efer(EFER_FFXSR, 0, false, false, &nof), None);
    assert_eq!(validate_efer(EFER_LME, 0, false, false, &nof), None);
    assert_eq!(validate_efer(EFER_SCE, 0, false, false, &nof), Some(EFER_SCE));
}

#[test]
fn mtrr_store() {
    let f = features();
    assert!(f.mtrr && f.phys_bits == 48);
    let mut m = MsrFile::new(&HOST);
    assert_eq!(m.read(MSR_MTRRCAP, &f), Ok(0x508));
    assert_eq!(m.write(MSR_MTRRCAP, 0, false, &f), Err(MsrErr::Gp));
    // default type: E, FE and a valid type only
    assert_eq!(m.write(MSR_MTRR_DEF_TYPE, 0xc06, false, &f), Ok(Effect::None));
    assert_eq!(m.read(MSR_MTRR_DEF_TYPE, &f), Ok(0xc06));
    for bad in [0x2u64, 0x3, 0x7, 0x1000, 0x106 | (1 << 9)] { assert_eq!(m.write(MSR_MTRR_DEF_TYPE, bad, false, &f), Err(MsrErr::Gp), "{bad:#x}"); }
    // fixed ranges: every byte a valid type
    assert!(m.write(0x250, 0x0606_0606_0606_0606, false, &f).is_ok());
    assert!(m.write(0x268, 0x0504_0100_0504_0100, false, &f).is_ok());
    assert_eq!(m.read(0x268, &f), Ok(0x0504_0100_0504_0100));
    assert_eq!(m.write(0x259, 0x0606_0606_0606_0206, false, &f), Err(MsrErr::Gp));
    assert_eq!(m.write(0x26f, 0x07, false, &f), Err(MsrErr::Gp));
    // variable ranges: type in base, valid bit in mask, reserved bits and bits above MAXPHYADDR
    assert!(m.write(0x200, 0x8000_0006, false, &f).is_ok());
    assert!(m.write(0x201, 0x0000_ffff_8000_0800, false, &f).is_ok());
    assert_eq!(m.read(0x201, &f), Ok(0x0000_ffff_8000_0800));
    assert_eq!(m.write(0x200, 0x2, false, &f), Err(MsrErr::Gp), "type 2");
    assert_eq!(m.write(0x200, 0x106, false, &f), Err(MsrErr::Gp), "base reserved 11:8");
    assert_eq!(m.write(0x202, 1 << 48, false, &f), Err(MsrErr::Gp), "base above MAXPHYADDR");
    assert_eq!(m.write(0x203, 0x7ff, false, &f), Err(MsrErr::Gp), "mask reserved 10:0");
    assert_eq!(m.write(0x203, 1 << 52, false, &f), Err(MsrErr::Gp));
    assert!(m.write(0x20e, 0x6, false, &f).is_ok() && m.write(0x20f, 0x800, false, &f).is_ok());
    assert_eq!(m.read(0x210, &f), Err(MsrErr::Gp));
    // without the MTRR CPUID bit the MSRs do not exist
    let nof = MsrFeatures { mtrr: false, ..f };
    assert_eq!(m.read(0x2ff, &nof), Err(MsrErr::Gp));
    assert_eq!(m.write(0x250, 0, true, &nof), Err(MsrErr::Gp));
}

#[test]
fn mce_banks() {
    let f = features();
    let mut m = MsrFile::new(&HOST);
    assert_eq!(m.read(MSR_MCG_CAP, &f), Ok(MCG_CTL_P | 10));
    assert_eq!(m.banks.len(), 10);
    // reset: every bank's CTL enabled, the rest zero; MCG_CTL all ones
    assert_eq!(m.read(0x400, &f), Ok(!0));
    assert_eq!(m.read(0x401, &f), Ok(0));
    assert_eq!(m.read(MSR_MCG_CTL, &f), Ok(!0));
    assert_eq!(m.read(0x428, &f), Err(MsrErr::Gp), "bank 10 does not exist");
    assert_eq!(m.write(0x428, 0, true, &f), Err(MsrErr::Gp));
    // CTL: 0 or all ones for the guest
    assert_eq!(m.write(0x404, 5, false, &f), Err(MsrErr::Gp));
    assert!(m.write(0x404, 0, false, &f).is_ok());
    assert_eq!(m.read(0x404, &f), Ok(0));
    // STATUS: guest may only clear it unless HWCR.McStatusWrEn; the host sets any value
    assert_eq!(m.write(0x405, 0x8000_0000_0000_0000, false, &f), Err(MsrErr::Gp));
    assert!(m.write(0x405, 0, false, &f).is_ok());
    assert!(m.write(0x405, 0x8000_0000_0000_0000, true, &f).is_ok());
    assert_eq!(m.read(0x405, &f), Ok(0x8000_0000_0000_0000));
    m.write(MSR_HWCR, HWCR_MC_STATUS_WR_EN, false, &f).unwrap();
    assert!(m.write(0x409, 0x1234, false, &f).is_ok());
    // ADDR/MISC free
    assert!(m.write(0x406, 0xdead, false, &f).is_ok() && m.write(0x407, 0xbeef, false, &f).is_ok());
    // MCG_STATUS: only RIPV/EIPV/MCIP for the guest
    m.write(MSR_MCG_STATUS, 0xff, false, &f).unwrap();
    assert_eq!(m.read(MSR_MCG_STATUS, &f), Ok(7));
    assert_eq!(m.write(MSR_MCG_CTL, 7, false, &f), Err(MsrErr::Gp));
    assert_eq!(m.write(MSR_MCG_CAP, 0, false, &f), Err(MsrErr::Gp));
    // KVM_X86_SETUP_MCE
    assert_eq!(MsrFile::mce_cap_supported() & 0xff, 32);
    assert!(m.setup_mce(MCG_CTL_P | 4).is_ok());
    assert_eq!(m.banks.len(), 4);
    assert!(m.setup_mce(0x0100_010a).is_err(), "SER_P is not offered: QEMU masks the cap with GET_MCE_CAP_SUPPORTED first");
    assert!(m.setup_mce(33).is_err());
    assert!(m.setup_mce(MCG_CTL_P | 32).is_ok());
    assert!(m.setup_mce(0).is_ok());
    assert_eq!(m.read(MSR_MCG_CTL, &f), Err(MsrErr::Gp), "no MCG_CTL without CTL_P");
}

#[test]
fn hwcr_de_cfg_osvw_patch_level() {
    let f = features();
    let mut m = MsrFile::new(&HOST);
    assert_eq!(m.read(MSR_HWCR, &f), Ok(0));
    assert!(m.write(MSR_HWCR, (1 << 3) | (1 << 6) | (1 << 8), false, &f).is_ok());
    assert_eq!(m.read(MSR_HWCR, &f), Ok(0), "ignored bits read as zero");
    assert_eq!(m.write(MSR_HWCR, 1 << 24, false, &f), Err(MsrErr::Gp));
    assert_eq!(m.write(MSR_HWCR, 1 << 0, false, &f), Err(MsrErr::Gp));
    // DE_CFG: LFENCE serialising is the only bit
    assert_eq!(m.read(MSR_DE_CFG, &f), Ok(2));
    assert_eq!(m.write(MSR_DE_CFG, 2 | (1 << 9), false, &f), Err(MsrErr::Gp));
    assert!(m.write(MSR_DE_CFG, 2, false, &f).is_ok());
    // OSVW: host-set, read-only for the guest, needs the CPUID bit
    assert_eq!(m.read(MSR_OSVW_ID_LENGTH, &f), Ok(3));
    assert_eq!(m.write(MSR_OSVW_ID_LENGTH, 4, false, &f), Err(MsrErr::Gp));
    assert!(m.write(MSR_OSVW_STATUS, 6, true, &f).is_ok());
    assert_eq!(m.read(MSR_OSVW_STATUS, &f), Ok(6));
    let noosvw = MsrFeatures { osvw: false, ..f };
    assert_eq!(m.read(MSR_OSVW_STATUS, &noosvw), Err(MsrErr::Gp));
    // PATCH_LEVEL: host value, guest writes are ignored
    assert_eq!(m.read(MSR_PATCH_LEVEL, &f), Ok(0x0a60_120a));
    assert!(m.write(MSR_PATCH_LEVEL, 0, false, &f).is_ok());
    assert_eq!(m.read(MSR_PATCH_LEVEL, &f), Ok(0x0a60_120a));
    assert!(m.write(MSR_PATCH_LEVEL, 0x0a60_1209, true, &f).is_ok());
    assert_eq!(m.read(MSR_PATCH_LEVEL, &f), Ok(0x0a60_1209));
}

#[test]
fn speculation_msrs() {
    let f = features();
    assert!(f.ibrs && f.ibpb && f.stibp && f.ssbd && f.arch_cap);
    let mut m = MsrFile::new(&HOST);
    assert_eq!(m.write(MSR_SPEC_CTRL, SPEC_CTRL_IBRS | SPEC_CTRL_STIBP | SPEC_CTRL_SSBD, false, &f), Ok(Effect::None));
    assert_eq!(m.read(MSR_SPEC_CTRL, &f), Ok(7));
    assert_eq!(m.write(MSR_SPEC_CTRL, 1 << 3, false, &f), Err(MsrErr::Gp));
    // PSFD only with its CPUID bit
    assert_eq!(m.write(MSR_SPEC_CTRL, SPEC_CTRL_PSFD, false, &MsrFeatures { psfd: false, ..f }), Err(MsrErr::Gp));
    // no speculation CPUID bit at all: MSR absent
    let none = MsrFeatures { ibrs: false, stibp: false, ssbd: false, psfd: false, ibpb: false, arch_cap: false, ..f };
    assert_eq!(m.read(MSR_SPEC_CTRL, &none), Err(MsrErr::Gp));
    assert_eq!(m.write(MSR_PRED_CMD, 1, false, &none), Err(MsrErr::Gp));
    assert_eq!(m.read(MSR_ARCH_CAPABILITIES, &none), Err(MsrErr::Gp));
    // PRED_CMD is write-only
    assert_eq!(m.write(MSR_PRED_CMD, 1, false, &f), Ok(Effect::Ibpb));
    assert_eq!(m.write(MSR_PRED_CMD, 0, false, &f), Ok(Effect::None));
    assert_eq!(m.write(MSR_PRED_CMD, 2, false, &f), Err(MsrErr::Gp));
    assert_eq!(m.read(MSR_PRED_CMD, &f), Err(MsrErr::Gp));
    // ARCH_CAPABILITIES: read-only for the guest
    assert_eq!(m.read(MSR_ARCH_CAPABILITIES, &f), Ok(ARCH_CAP_SUPPORTED));
    assert_eq!(m.write(MSR_ARCH_CAPABILITIES, 0, false, &f), Err(MsrErr::Gp));
    assert!(m.write(MSR_ARCH_CAPABILITIES, 0, true, &f).is_ok());
    assert_eq!(m.write(MSR_ARCH_CAPABILITIES, 1 << 62, true, &f), Err(MsrErr::Gp));
}

#[test]
fn pmu_is_raz_wi() {
    let f = features();
    let mut m = MsrFile::new(&HOST);
    for idx in (0xc001_0000u32..=0xc001_0007).chain(0xc001_0200..=0xc001_020b).chain(0xc000_0300..=0xc000_0303) {
        assert_eq!(m.write(idx, 0x1234, false, &f), Ok(Effect::None), "{idx:#x}");
        assert_eq!(m.read(idx, &f), Ok(0), "{idx:#x}");
    }
    // neighbours are not swallowed
    for idx in [0xc000_ffff_u32, 0xc001_0008, 0xc001_01ff, 0xc001_020c, 0xc000_0304, 0xc000_02ff] { assert_eq!(m.read(idx, &f), Err(MsrErr::Gp), "{idx:#x}"); }
}

#[test]
fn feature_derivation_from_the_golden_table() {
    let f = features();
    assert_eq!(f.phys_bits, 48);
    assert!(f.rdtscp && f.osvw && f.psfd);
}

#[test]
fn virt_spec_ctrl_msr() {
    let f = MsrFeatures { virt_ssbd: true, ..features() };
    let mut m = MsrFile::new(&HOST);
    assert_eq!(m.read(MSR_VIRT_SPEC_CTRL, &f), Ok(0));
    assert_eq!(m.write(MSR_VIRT_SPEC_CTRL, SPEC_CTRL_SSBD, false, &f), Ok(Effect::None));
    assert_eq!(m.read(MSR_VIRT_SPEC_CTRL, &f), Ok(4));
    // only bit 2 exists
    assert_eq!(m.write(MSR_VIRT_SPEC_CTRL, 1, false, &f), Err(MsrErr::Gp));
    assert_eq!(m.write(MSR_VIRT_SPEC_CTRL, 8, false, &f), Err(MsrErr::Gp));
    // absent without the CPUID bit
    let off = MsrFeatures { virt_ssbd: false, ..f };
    assert_eq!(m.read(MSR_VIRT_SPEC_CTRL, &off), Err(MsrErr::Gp));
    assert_eq!(m.write(MSR_VIRT_SPEC_CTRL, 0, false, &off), Err(MsrErr::Gp));
}

/// SPEC_CTRL and PRED_CMD keep only bits the host CPU has.
#[test]
fn speculation_bits_are_limited_to_the_host() {
    let all = kvm::x86::cpuid::Entry { function: 0x8000_0008, index: 0, flags: 0, eax: 48, ebx: !0, ecx: 0, edx: 0 };
    let mut f = MsrFeatures::from_cpuid(&[all]);
    let mut m = MsrFile::new(&HostMsrs::default());
    assert_eq!(m.write(MSR_SPEC_CTRL, 0x87, false, &f), Ok(Effect::None));
    assert!(f.virt_ssbd);
    f.limit_to_host(1 << 14 | 1 << 15); // IBRS and STIBP only
    assert!(!f.virt_ssbd);
    assert_eq!(m.write(MSR_SPEC_CTRL, 3, false, &f), Ok(Effect::None));
    for v in [1u64 << 2, 1 << 7] { assert_eq!(m.write(MSR_SPEC_CTRL, v, true, &f), Err(MsrErr::Gp), "{v:#x}"); }
    assert_eq!(m.write(MSR_PRED_CMD, 1, false, &f), Err(MsrErr::Gp));
}

/// KVM_GET/SET_MSRS of the speculation controls for a guest whose CPUID does not show them.
#[test]
fn userspace_reaches_the_speculation_msrs_without_guest_cpuid() {
    let plain = kvm::x86::cpuid::Entry { function: 0x8000_0008, index: 0, flags: 0, eax: 48, ebx: 0, ecx: 0, edx: 0 };
    let mut f = MsrFeatures::from_cpuid(&[plain]);
    f.limit_to_host(1 << 14 | 1 << 24); // the host has IBRS and SSBD
    let mut m = MsrFile::new(&HostMsrs::default());
    for (msr, good, bad) in [(MSR_SPEC_CTRL, 5u64, 2u64), (MSR_VIRT_SPEC_CTRL, 4, 1)] {
        assert_eq!(m.read_host(msr, &f), Ok(0));
        assert_eq!(m.write(msr, good, true, &f), Ok(Effect::None));
        assert_eq!(m.read_host(msr, &f), Ok(good));
        assert_eq!(m.write(msr, bad, true, &f), Err(MsrErr::Gp), "a bit the host lacks");
        assert_eq!(m.write(msr, 0, true, &f), Ok(Effect::None));
        // The guest itself still gets #GP.
        assert_eq!(m.read(msr, &f), Err(MsrErr::Gp));
        assert_eq!(m.write(msr, 0, false, &f), Err(MsrErr::Gp));
    }
}
