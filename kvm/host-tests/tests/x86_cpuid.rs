// CPUID: KVM_GET_SUPPORTED_CPUID computed from the golden Zen 4 host CPUID (tests/golden/kvm-x86/zen4) must equal Linux
// KVM's answer except for the intended masks listed below, each with its reason.
use kvm::x86::cpuid::*;
use std::collections::BTreeMap;

fn golden(name: &str) -> String {
    let p = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/golden/kvm-x86/zen4").join(name);
    std::fs::read_to_string(&p).unwrap_or_else(|e| panic!("{p:?}: {e}"))
}

/// `raw <leaf> <idx>: eax=..` / `cpuid <leaf> idx <idx> flags <f>: eax=..` -> map (leaf, idx) -> regs.
fn parse(text: &str) -> BTreeMap<(u32, u32), (u32, [u32; 4])> {
    let mut m = BTreeMap::new();
    for l in text.lines() {
        let Some((head, regs)) = l.split_once(':') else { continue };
        let h: Vec<&str> = head.split_whitespace().collect();
        let (leaf, idx, flags) = match h.as_slice() {
            ["raw", l, i] => (l, i, "0"),
            ["cpuid", l, "idx", i, "flags", f] => (l, i, *f),
            _ => continue,
        };
        let r: Vec<u32> = regs.split_whitespace().map(|f| u32::from_str_radix(f.split('=').nth(1).unwrap(), 16).unwrap()).collect();
        m.insert((u32::from_str_radix(leaf, 16).unwrap(), u32::from_str_radix(idx, 16).unwrap()), (flags.parse().unwrap(), [r[0], r[1], r[2], r[3]]));
    }
    m
}

fn ours(opts: &Opts) -> Vec<Entry> {
    let host = parse(&golden("host-cpuid-raw.txt"));
    supported_cpuid(&|f, i| host.get(&(f, i)).map(|x| x.1).unwrap_or([0; 4]), opts)
}

/// (leaf, subleaf, register 0..3 = eax..edx, xor of ours against Linux KVM's golden, reason). The set of differences must equal
/// this table exactly: a new difference fails, and so does a stale row.
const ALLOWED: &[(u32, u32, usize, u32, &str)] = &[
    (1, 0, 1, 0x0400_0000, "EBX[31:24] initial APIC id: per vCPU, set by userspace/guest filter; the golden captured CPU 4"),
    (7, 0, 1, 0xd023_0002, "TSC_ADJUST (1, MSR not emulated); AVX-512 F/DQ/IFMA/BW/VL/CD (16, 17, 21, 28, 30, 31) hidden by the XCR0<=7 cap (D5)"),
    (7, 0, 2, 0x0000_58ca, "AVX-512 VBMI/VBMI2/VNNI/BITALG/VPOPCNTDQ (1, 6, 11, 12, 14), PKU (3), CET_SS (7): hidden (D5)"),
    (7, 0, 3, 0x1000_0000, "bit 28 (L1D_FLUSH): the IA32_FLUSH_CMD MSR is not emulated"),
    (7, 1, 0, 0x0000_0020, "AVX512_BF16: hidden (D5)"),
    (0xb, 0, 3, 0x0000_0004, "x2APIC id: per vCPU, filled by the guest filter; the golden captured CPU 4"),
    (0xd, 0, 0, 0x0000_02e0, "XCR0 capped at 7 (D5): opmask, ZMM_Hi256, Hi16_ZMM, PKRU hidden"),
    (0xd, 0, 1, 0x0000_0ac8, "XSAVE size for XCR0=7 is 0x340 (golden 0x988 covers AVX-512+PKRU)"),
    (0xd, 0, 2, 0x0000_0ac8, "max XSAVE size for supported XCR0 is 0x340"),
    (0xd, 1, 0, 0x0000_0008, "XSAVES hidden (D5): no supervisor state, no XSS"),
    (0xd, 1, 1, 0x0000_0af0, "XSAVEC size for XCR0|XSS = 0x340"),
    (0xd, 1, 2, 0x0000_1800, "XSS supported bits (CET_U/CET_S) hidden (D5): XSS = 0"),
    (0x4000_0001, 0, 0, 0x0000_7ef2, "KVM PV features: only CLOCKSOURCE, CLOCKSOURCE2, CLOCKSOURCE_STABLE_BIT offered (D5)"),
    (0x8000_0001, 0, 2, 0x0080_0004, "SVM hidden (no nested SVM, D5); PerfCtrExtCore hidden (no guest PMU)"),
    (0x8000_0008, 0, 1, 0x6214_0000, "bits 18 (IBRS_PREFERRED) and 29 (BTC_NO) are host hints we pass through (Linux hides them); bits 20, 25 (VIRT_SSBD, MSR not emulated) and 30 (IBPB_RET) are not claimed"),
    (0x8000_000a, 0, 0, 0x0000_0001, "SVM revision: SVM hidden (D5)"),
    (0x8000_000a, 0, 1, 0x0000_0008, "SVM ASIDs: SVM hidden (D5)"),
    (0x8000_000a, 0, 3, 0x1203_147b, "SVM features: SVM hidden (D5)"),
    (0x8000_0021, 0, 0, 0x1802_0160, "Linux synthesises NullSelectClearsBase (5) and reports bits 17, 27, 28 that the host leaf does not; UpperAddressIgnore (6) and AutomaticIBRS (8) hidden: guest EFER.UAIE/AIBRSE not accepted"),
    (0x8000_0021, 0, 2, 0x0000_0080, "ECX[7]: set by Linux, not reported by the host leaf; not claimed"),
    (0x8000_0022, 0, 0, 0x0000_0001, "PerfMonV2 hidden (no guest PMU, D5)"),
    (0x8000_0022, 0, 1, 0x0000_0006, "PMU counter counts hidden (no guest PMU, D5)"),
];

/// Golden entries we do not emit: XSAVE components beyond XCR0=7 (D5).
const ONLY_GOLD: &[(u32, u32, &str)] = &[
    (0xd, 5, "opmask state: AVX-512 hidden (D5)"),
    (0xd, 6, "ZMM_Hi256 state: AVX-512 hidden (D5)"),
    (0xd, 7, "Hi16_ZMM state: AVX-512 hidden (D5)"),
    (0xd, 9, "PKRU state: PKU hidden (D5)"),
    (0xd, 0xb, "CET_U state: CET hidden (D5)"),
    (0xd, 0xc, "CET_S state: CET hidden (D5)"),
];

#[test]
fn supported_matches_golden_except_intended_masks() {
    let g = parse(&golden("kvm-supported-cpuid.txt"));
    let o = ours(&Opts::default());
    let mut diffs: Vec<(u32, u32, usize, u32)> = Vec::new();
    let mut only_ours = Vec::new();
    for e in &o {
        match g.get(&(e.function, e.index)) {
            None => only_ours.push((e.function, e.index)),
            Some((fl, r)) => {
                assert_eq!(*fl, e.flags, "flags of {:08x}/{:x}", e.function, e.index);
                for k in 0..4 { if r[k] != e.regs()[k] { diffs.push((e.function, e.index, k, r[k] ^ e.regs()[k])); } }
            }
        }
    }
    assert!(only_ours.is_empty(), "entries Linux does not have: {only_ours:x?}");
    let mut only_gold: Vec<(u32, u32)> = g.keys().filter(|k| !o.iter().any(|e| (e.function, e.index) == **k)).cloned().collect();
    let mut want: Vec<(u32, u32, usize, u32)> = ALLOWED.iter().map(|a| (a.0, a.1, a.2, a.3)).collect();
    diffs.sort(); want.sort();
    assert_eq!(diffs, want, "differences vs golden (leaf, idx, reg, xor) != the allowed table");
    only_gold.sort();
    let mut want_gold: Vec<(u32, u32)> = ONLY_GOLD.iter().map(|a| (a.0, a.1)).collect();
    want_gold.sort();
    assert_eq!(only_gold, want_gold);
    assert!(ALLOWED.iter().all(|a| a.4.len() > 10) && ONLY_GOLD.iter().all(|a| a.2.len() > 10));
}

fn find(o: &[Entry], f: u32, i: u32) -> Entry { *o.iter().find(|e| e.function == f && e.index == i).unwrap() }

#[test]
fn hidden_features_are_hidden() {
    let o = ours(&Opts::default());
    let e1 = find(&o, 1, 0);
    assert_eq!(e1.ecx & (1 << 3), 0, "MONITOR");
    assert_eq!(e1.ecx & (1 << 27), 0, "OSXSAVE is dynamic");
    assert_ne!(e1.ecx & (1 << 31), 0, "hypervisor bit");
    assert_ne!(e1.ecx & (1 << 24), 0, "TSC_DEADLINE with an in-kernel LAPIC");
    assert_ne!(e1.ecx & (1 << 21), 0, "x2APIC with an in-kernel LAPIC");
    assert_eq!(e1.edx & (1 << 28), 0, "HTT is userspace's");
    let e7 = find(&o, 7, 0);
    assert_eq!(e7.ebx & ((1 << 16) | (1 << 17) | (1 << 21) | (1 << 26) | (1 << 27) | (1 << 28) | (1 << 30) | (1 << 31)), 0, "AVX-512");
    assert_eq!(e7.ecx & ((1 << 3) | (1 << 4) | (1 << 7) | (1 << 16)), 0, "PKU/OSPKE/CET_SS/LA57");
    let d0 = find(&o, 0xd, 0);
    assert_eq!(d0.eax & !7, 0, "XCR0 <= 7");
    assert_eq!(d0.edx, 0);
    assert_eq!(find(&o, 0xd, 1).eax & 8, 0, "XSAVES");
    let e1x = find(&o, 0x8000_0001, 0);
    assert_eq!(e1x.ecx & (1 << 2), 0, "SVM");
    assert_eq!(e1x.ecx & (1 << 10), 0, "IBS");
    assert_eq!(e1x.ecx & (1 << 29), 0, "MWAITX");
    assert_eq!(find(&o, 0x8000_0008, 0).ebx & (1 << 4), 0, "RDPRU");
    assert_eq!(find(&o, 0x8000_0008, 0).ebx & (1 << 1), 0, "InstRetCntMsr");
    assert_eq!(find(&o, 0x8000_0007, 0).edx, 1 << 8, "invariant TSC only");
    for f in [5u32, 0xa, 0x8000_000a, 0x8000_001b, 0x8000_001f, 0x8000_0020, 0x8000_0022] {
        assert_eq!(find(&o, f, 0).regs(), [0; 4], "leaf {f:#x}");
    }
    assert_eq!(find(&o, 6, 0).regs(), [4, 0, 0, 0]);
    let kvm = find(&o, 0x4000_0001, 0);
    assert_eq!(kvm.eax, (1 << 0) | (1 << 3) | (1 << 24));
    assert_eq!(find(&o, 0x4000_0000, 0).eax, 0x4000_0001);
    assert_eq!(find(&o, 0, 0).eax, 0x10);
    assert_eq!(find(&o, 0x8000_0000, 0).eax, 0x8000_0022);
}

#[test]
fn without_in_kernel_lapic_no_x2apic_or_deadline() {
    let o = ours(&Opts { lapic_in_kernel: false });
    let e1 = find(&o, 1, 0);
    assert_eq!(e1.ecx & ((1 << 21) | (1 << 24)), 0);
    assert_ne!(e1.ecx & (1 << 31), 0);
}

#[test]
fn cache_topology_ends_with_a_null_entry() {
    let o = ours(&Opts::default());
    let c: Vec<&Entry> = o.iter().filter(|e| e.function == 0x8000_001d).collect();
    assert_eq!(c.len(), 5);
    assert!(c[..4].iter().all(|e| e.eax & 0x1f != 0));
    assert_eq!(c[4].regs(), [0; 4]);
    assert!(c.iter().all(|e| e.flags == FLAG_SIGNIFICANT_INDEX));
}

#[test]
fn emulated_is_empty() { assert!(emulated_cpuid().is_empty()); }

/// What a QEMU `-cpu host` guest table looks like after it takes our supported table and fills the per-vCPU fields.
fn guest_table() -> Vec<Entry> { ours(&Opts::default()) }

#[test]
fn guest_filter_dynamic_fields() {
    let t = guest_table();
    let g = GuestCpuid { table: &t };
    let d = Dyn { apic_id: 0x1234, cr4_osxsave: false, apic_enabled: true, xcr0: 3 };
    let r = g.exec(1, 0, &d);
    assert_eq!(r[1] >> 24, 0x34, "apic id low byte");
    assert_eq!(r[2] & (1 << 27), 0);
    assert_ne!(r[3] & (1 << 9), 0);
    let r = g.exec(1, 0, &Dyn { cr4_osxsave: true, apic_enabled: false, ..d });
    assert_ne!(r[2] & (1 << 27), 0, "OSXSAVE follows CR4");
    assert_eq!(r[3] & (1 << 9), 0, "APIC bit follows IA32_APIC_BASE.EN");
    assert_eq!(g.exec(0xd, 0, &Dyn { xcr0: 1, ..d })[1], 576);
    assert_eq!(g.exec(0xd, 0, &Dyn { xcr0: 7, ..d })[1], 832);
    assert_eq!(g.exec(0xd, 0, &Dyn { xcr0: 0xff, ..d })[1], 832, "XCR0 is capped at 7");
    assert_eq!(g.exec(0xb, 0, &d)[3], 0x1234);
    assert_eq!(g.exec(0x8000_001e, 0, &d)[0], 0x1234);
}

#[test]
fn guest_out_of_range_reads_zero_amd_style() {
    let t = guest_table();
    let g = GuestCpuid { table: &t };
    let d = Dyn::default();
    assert_eq!(g.exec(0x11, 0, &d), [0; 4], "above the highest basic leaf: zero, not the max basic leaf");
    assert_eq!(g.exec(0x8000_0023, 0, &d), [0; 4]);
    assert_eq!(g.exec(0x4000_0002, 0, &d), [0; 4]);
    assert_eq!(g.exec(0xc000_0000, 0, &d), [0; 4]);
    assert_eq!(g.exec(7, 5, &d), [0; 4], "missing subleaf");
    assert_ne!(g.exec(0x4000_0001, 0, &d)[0], 0);
    assert_eq!(g.exec(0, 0, &d)[1], 0x6874_7541);
    // a table without the 0x4000_0000 base answers zero for the whole range
    let t2: Vec<Entry> = t.iter().filter(|e| e.function < 0x4000_0000).cloned().collect();
    assert_eq!(GuestCpuid { table: &t2 }.exec(0x4000_0001, 0, &d), [0; 4]);
}

#[test]
fn excess_feature_check() {
    let sup = ours(&Opts::default());
    assert!(excess_features(&sup, &sup).is_empty());
    let mut t = sup.clone();
    for e in t.iter_mut() {
        if e.function == 1 { e.ecx |= (1 << 27) | (1 << 3); e.edx |= 1 << 9; }
        if e.function == 7 && e.index == 0 { e.ebx |= 1 << 16; }
        if e.function == 0x8000_0001 { e.ecx |= 1 << 2; }
    }
    let x = excess_features(&t, &sup);
    assert_eq!(x, vec![
        Excess { function: 1, index: 0, reg: 2, bits: 1 << 3 },
        Excess { function: 7, index: 0, reg: 1, bits: 1 << 16 },
        Excess { function: 0x8000_0001, index: 0, reg: 2, bits: 1 << 2 },
    ]);
}
