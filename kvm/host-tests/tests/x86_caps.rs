// SVM feature parsing against the golden CPUID dumps (tests/golden/kvm-x86/zen4): the real Zen 4 host
// (7950X) and the nested L1 probe (what an L1 under that host sees, 16 ASIDs).
use kvm::x86::caps::*;

fn golden(name: &str) -> String {
    let p = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/golden/kvm-x86/zen4").join(name);
    std::fs::read_to_string(&p).unwrap_or_else(|e| panic!("{p:?}: {e}"))
}

/// `<tag> <leaf> <idx>: eax=.. ebx=.. ecx=.. edx=..` -> [eax, ebx, ecx, edx] of the first line for `want`.
fn leaf0(text: &str, want: u32) -> Option<[u32; 4]> {
    for l in text.lines() {
        let mut t = l.split_whitespace();
        let (Some(tag), Some(lf)) = (t.next(), t.next()) else { continue };
        if tag != "raw" && tag != "cpuid" { continue }
        let Ok(lf) = u32::from_str_radix(lf, 16) else { continue };
        if lf != want { continue }
        let mut r = [0u32; 4];
        for (i, f) in t.filter(|f| f.contains('=')).take(4).enumerate() { r[i] = u32::from_str_radix(f.split('=').nth(1)?, 16).ok()?; }
        // first sub-leaf only
        return Some(r);
    }
    None
}

fn raw_from(text: &str, vm_cr: u64) -> SvmRaw {
    let max = leaf0(text, 0x8000_0000).unwrap()[0];
    let e1 = leaf0(text, 0x8000_0001).unwrap();
    let a = leaf0(text, 0x8000_000a).unwrap();
    SvmRaw { max_ext_leaf: max, ext1_ecx: e1[2], eax: a[0], ebx: a[1], edx: a[3], vm_cr }
}

#[test]
fn zen4_host() {
    let caps = SvmCaps::parse(&raw_from(&golden("host-cpuid-raw.txt"), 0)).unwrap();
    assert_eq!(caps.revision, 1);
    assert_eq!(caps.nasid, 0x8000);
    assert_eq!(caps.max_guest_asid(), 0x7fff);
    assert_eq!(caps.features, 0x1ebf_bcff);
    for f in [feat::NP, feat::NRIPS, feat::VMCB_CLEAN, feat::FLUSH_BY_ASID, feat::DECODE_ASSISTS,
              feat::PAUSE_FILTER, feat::PAUSE_FILTER_THRESHOLD, feat::AVIC, feat::VGIF, feat::VNMI,
              feat::TSC_RATE_MSR, feat::SPEC_CTRL, feat::X2AVIC] {
        assert!(caps.has(f), "{f:#x}");
    }
}

#[test]
fn nested_l1() {
    let caps = SvmCaps::parse(&raw_from(&golden("nested-l1-probe.txt"), 0)).unwrap();
    assert_eq!(caps.revision, 1);
    assert_eq!(caps.nasid, 16);
    assert_eq!(caps.features, 0x1203_147b);
    assert_eq!(caps.max_guest_asid(), 15);
    assert!(caps.has(feat::NP | feat::NRIPS | feat::VMCB_CLEAN | feat::FLUSH_BY_ASID | feat::PAUSE_FILTER | feat::VGIF | feat::VNMI));
    // what an L1 lacks: the design relies on this (TscRate and DecodeAssists are bare-metal only)
    assert!(!caps.has(feat::DECODE_ASSISTS));
    assert!(!caps.has(feat::AVIC));
    assert!(!caps.has(feat::SVML));
    let names: Vec<_> = caps.names().collect();
    assert!(names.contains(&"npt") && names.contains(&"flushbyasid") && !names.contains(&"avic"));
}

#[test]
fn unavailable_cases() {
    let host = raw_from(&golden("host-cpuid-raw.txt"), 0);
    let mut r = host;
    r.ext1_ecx &= !EXT1_ECX_SVM;
    assert_eq!(SvmCaps::parse(&r), Err(SvmUnavail::NoSvm));
    let mut r = host;
    r.max_ext_leaf = 0x8000_0008;
    assert_eq!(SvmCaps::parse(&r), Err(SvmUnavail::NoLeaf));
    let mut r = host;
    r.vm_cr = VM_CR_SVMDIS | VM_CR_LOCK;
    assert_eq!(SvmCaps::parse(&r), Err(SvmUnavail::DisabledByFirmware { locked: true }));
    r.vm_cr = VM_CR_SVMDIS;
    assert_eq!(SvmCaps::parse(&r), Err(SvmUnavail::DisabledByFirmware { locked: false }));
    let mut r = host;
    r.edx &= !feat::NP;
    assert_eq!(SvmCaps::parse(&r), Err(SvmUnavail::NoNpt));
    let mut r = host;
    r.ebx = 0;
    assert_eq!(SvmCaps::parse(&r), Err(SvmUnavail::BadLeaf));
    // a non-AMD CPU: no extended SVM leaf at all
    assert_eq!(SvmCaps::parse(&SvmRaw::default()), Err(SvmUnavail::NoSvm));
}
