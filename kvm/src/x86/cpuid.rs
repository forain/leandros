//! CPUID for the x86 KVM host (AMD SVM): what `KVM_GET_SUPPORTED_CPUID` returns (the host CPUID
//! masked by an explicit hide/expose table, orch design svm.md D5) and the filter applied when the
//! guest executes CPUID (lookup in the table userspace set with `KVM_SET_CPUID2`, plus the dynamic
//! fields).
//!
//! Sources: AMD APM Vol. 3 appendix E (CPUID Fn0000_0001, Fn0000_0007, Fn0000_000D, Fn8000_0001,
//! Fn8000_0007, Fn8000_0008, Fn8000_0021), Vol. 2 sec. 14 (XSAVE). Linux KVM's answer
//! (`tests/golden/kvm-x86/zen4/kvm-supported-cpuid.txt`) is the cross-check, not a source.
use alloc::vec::Vec;

/// `KVM_CPUID_FLAG_SIGNIFCANT_INDEX`.
pub const FLAG_SIGNIFICANT_INDEX: u32 = 1;

/// One `struct kvm_cpuid_entry2` (the padding is not kept).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Entry {
    pub function: u32,
    pub index: u32,
    pub flags: u32,
    pub eax: u32,
    pub ebx: u32,
    pub ecx: u32,
    pub edx: u32,
}

impl Entry {
    pub fn regs(&self) -> [u32; 4] { [self.eax, self.ebx, self.ecx, self.edx] }
    fn new(function: u32, index: u32, flags: u32, r: [u32; 4]) -> Entry {
        Entry { function, index, flags, eax: r[0], ebx: r[1], ecx: r[2], edx: r[3] }
    }
}

/// The only XCR0 bits a guest may enable (x87, SSE, AVX). D5: guest XCR0 is a subset of 7.
pub const XCR0_SUPPORTED: u64 = 7;
/// Highest basic leaf we report.
pub const MAX_BASIC: u32 = 0x10;
/// Highest extended leaf we report.
pub const MAX_EXT: u32 = 0x8000_0022;
/// KVM paravirtual leaves.
pub const KVM_SIG_LEAF: u32 = 0x4000_0000;
pub const KVM_FEAT_LEAF: u32 = 0x4000_0001;
/// KVM_FEATURE_CLOCKSOURCE | CLOCKSOURCE2 | CLOCKSOURCE_STABLE_BIT: the only PV features offered.
pub const KVM_FEATURES: u32 = (1 << 0) | (1 << 3) | (1 << 24);

/// Bit masks of the hide/expose table. `KEEP_*` = host bit is passed through when set; bits not
/// listed are hidden. Every bit is a decision recorded next to it.
pub mod mask {
    /// Fn0000_0001 ECX kept from the host: SSE3, PCLMULQDQ, SSSE3, FMA, CX16, SSE4.1, SSE4.2, x2APIC (only
    /// with an in-kernel LAPIC, see `Opts`), MOVBE, POPCNT, AES, XSAVE, AVX, F16C, RDRAND. Hidden: MONITOR (3,
    /// D5), VMX, OSXSAVE (27, dynamic: follows the guest CR4), PCID (17, not virtualised), SDBG, PDCM, ...
    pub const L1_ECX: u32 = (1 << 0) | (1 << 1) | (1 << 9) | (1 << 12) | (1 << 13) | (1 << 19) | (1 << 20)
        | (1 << 22) | (1 << 23) | (1 << 25) | (1 << 26) | (1 << 28) | (1 << 29) | (1 << 30);
    pub const L1_ECX_X2APIC: u32 = 1 << 21;
    pub const L1_ECX_TSC_DEADLINE: u32 = 1 << 24;
    pub const L1_ECX_OSXSAVE: u32 = 1 << 27;
    pub const L1_ECX_HYPERVISOR: u32 = 1 << 31;
    /// Fn0000_0001 EDX: everything the host has except HTT (28, userspace owns the topology).
    pub const L1_EDX_HIDE: u32 = 1 << 28;
    pub const L1_EDX_APIC: u32 = 1 << 9;

    /// Fn0000_0007_0 EBX: FSGSBASE, BMI1, AVX2, SMEP, BMI2, ERMS, INVPCID, RDSEED, ADX, SMAP, CLFLUSHOPT, CLWB,
    /// SHA. Hidden: PQM/PQE (12, 15), AVX-512 F/DQ/IFMA/CD/BW/VL (D5).
    /// TSC_ADJUST (bit 1) is always offered: the MSR is emulated in software (svmtime), like Linux KVM does.
    pub const L7_EBX_TSC_ADJUST: u32 = 1 << 1;
    pub const L7_EBX: u32 = (1 << 0) | (1 << 3) | (1 << 5) | (1 << 7) | (1 << 8) | (1 << 9) | (1 << 10)
        | (1 << 18) | (1 << 19) | (1 << 20) | (1 << 23) | (1 << 24) | (1 << 29);
    /// Fn0000_0007_0 ECX: UMIP, GFNI, VAES, VPCLMULQDQ, RDPID. Hidden: AVX-512 VBMI/VBMI2/VNNI/BITALG/
    /// VPOPCNTDQ, PKU/OSPKE, CET_SS, LA57 (D5).
    pub const L7_ECX: u32 = (1 << 2) | (1 << 8) | (1 << 9) | (1 << 10) | (1 << 22);
    /// Fn0000_0007_0 EDX: FSRM. SPEC_CTRL/STIBP/SSBD/ARCH_CAPABILITIES are added from the host speculation bits.
    pub const L7_EDX: u32 = 1 << 4;
    pub const L7_EDX_SPEC_CTRL: u32 = 1 << 26;
    pub const L7_EDX_STIBP: u32 = 1 << 27;
    pub const L7_EDX_ARCH_CAP: u32 = 1 << 29;
    pub const L7_EDX_SSBD: u32 = 1 << 31;
    /// Fn0000_0007_1 EAX: AVX-VNNI only (AVX512_BF16 hidden).
    pub const L7_1_EAX: u32 = 1 << 4;

    /// Fn0000_000D_1 EAX: XSAVEOPT, XSAVEC, XGETBV1. XSAVES (3) hidden (D5, no supervisor state).
    pub const LD1_EAX: u32 = 0x7;

    /// Fn8000_0001 ECX: LahfSahf, CmpLegacy, CR8Legacy, ABM, SSE4A, MisAlignSse, 3DNowPrefetch, OSVW, TopologyExtensions.
    /// Hidden: SVM (2), ExtApicSpace (3), IBS (10), SKINIT (12), WDT (13), PerfCtrExtCore/NB (23, 24), DataBkptExt (26),
    /// PerfTsc (27), L2I perf (28), MwaitExtended (29).
    pub const E1_ECX: u32 = (1 << 0) | (1 << 1) | (1 << 4) | (1 << 5) | (1 << 6) | (1 << 7) | (1 << 8) | (1 << 9) | (1 << 22);
    /// Fn8000_0007 EDX: invariant TSC only (bit 8).
    pub const E7_EDX: u32 = 1 << 8;
    /// Fn8000_0008 EBX: CLZERO, RstrFpErrPtrs, WBNOINVD, IBPB, IBRS, STIBP, always-on/preferred/same-mode IBRS bits, SSBD,
    /// SSB_NO, PSFD, BTC_NO. Hidden: InstRetCntMsr (1), RDPRU (4), MCOMMIT, IBPB_RET. VIRT_SSBD (25) is added by `mask_leaf` when the host has SSBD.
    pub const E8_EBX: u32 = (1 << 0) | (1 << 2) | (1 << 9) | (1 << 12) | (1 << 14) | (1 << 15) | (1 << 16) | (1 << 17)
        | (1 << 18) | (1 << 19) | (1 << 24) | (1 << 26) | (1 << 28) | (1 << 29);
    pub const E8_EBX_IBPB: u32 = 1 << 12;
    pub const E8_EBX_IBRS: u32 = 1 << 14;
    pub const E8_EBX_STIBP: u32 = 1 << 15;
    pub const E8_EBX_SSBD: u32 = 1 << 24;
    /// VIRT_SSBD: offered whenever the host can set SPEC_CTRL.SSBD (the MSR is emulated, `msr::MSR_VIRT_SPEC_CTRL`).
    pub const E8_EBX_VIRT_SSBD: u32 = 1 << 25;
    /// Fn8000_0021 EAX: NoNestedDataBp, FsGsKernelGsBaseNonSerializing, LFenceAlwaysSerializing, NullSelectClearsBase,
    /// NoSmmCtlMSR. Hidden: UpperAddressIgnore (6), AutomaticIBRS (8): the guest EFER bits are not accepted by `msr::validate_efer`.
    pub const E21_EAX: u32 = (1 << 0) | (1 << 1) | (1 << 2) | (1 << 5) | (1 << 9);
}

/// Options of the supported-CPUID computation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Opts {
    /// An in-kernel LAPIC exists (M2): x2APIC and TSC_DEADLINE are offered. D5: absent before that.
    pub lapic_in_kernel: bool,
}

impl Default for Opts { fn default() -> Self { Opts { lapic_in_kernel: true } } }

fn sat_max(v: u32, cap: u32) -> u32 { if v > cap { cap } else { v } }

/// Mask one host leaf into the supported answer. `h` is the host CPUID of (function, index).
/// `hostf` gives other host leaves (for the speculation bits that live in Fn8000_0008).
fn mask_leaf(function: u32, index: u32, h: [u32; 4], hostf: &dyn Fn(u32, u32) -> [u32; 4], o: &Opts) -> [u32; 4] {
    use mask::*;
    match (function, index) {
        (0, _) => [sat_max(h[0], MAX_BASIC), h[1], h[2], h[3]],
        (1, _) => {
            let mut ecx = (h[2] & L1_ECX) | L1_ECX_HYPERVISOR;
            if o.lapic_in_kernel { ecx |= h[2] & L1_ECX_X2APIC; ecx |= L1_ECX_TSC_DEADLINE; }
            // APIC id (31:24) is per vCPU and set by userspace/the filter.
            [h[0], h[1] & 0x00ff_ffff, ecx, h[3] & !L1_EDX_HIDE]
        }
        // MONITOR leaf hidden, cache leaf 4 is Intel (AMD uses Fn8000_001D), 2/3/9/0xA(PMU)/0xC/0xE: zero.
        (6, _) => [h[0] & (1 << 2), 0, 0, 0], // ARAT only; APERF/MPERF (ECX[0]) hidden
        (7, 0) => {
            let e8 = hostf(0x8000_0008, 0)[1];
            let mut edx = h[3] & L7_EDX;
            if e8 & (E8_EBX_IBRS | E8_EBX_IBPB) != 0 { edx |= L7_EDX_SPEC_CTRL; }
            if e8 & E8_EBX_STIBP != 0 { edx |= L7_EDX_STIBP; }
            if e8 & E8_EBX_SSBD != 0 { edx |= L7_EDX_SSBD; }
            edx |= L7_EDX_ARCH_CAP;
            [h[0], (h[1] & L7_EBX) | L7_EBX_TSC_ADJUST, h[2] & L7_ECX, edx]
        }
        (7, 1) => [h[0] & L7_1_EAX, 0, 0, 0],
        (0xb, _) => [0, 0, 0, 0], // topology is userspace's; edx (x2APIC id) is filled per vCPU
        (0xd, 0) => {
            // eax: supported XCR0 low; ebx: size for XCR0 = all supported; ecx: same; edx 0.
            let sz = xsave_size(hostf, XCR0_SUPPORTED);
            [(h[0] as u64 & XCR0_SUPPORTED) as u32, sz, sz, 0]
        }
        (0xd, 1) => {
            let sz = xsave_size(hostf, XCR0_SUPPORTED);
            [h[0] & LD1_EAX, sz, 0, 0] // ecx: XSS supported = 0
        }
        (0xd, 2) => h, // AVX state: size and standard offset from the host
        (0x4000_0000, _) => [KVM_FEAT_LEAF, 0x4b4d_564b, 0x564b_4d56, 0x0000_004d],
        (0x4000_0001, _) => [KVM_FEATURES, 0, 0, 0],
        (0x8000_0000, _) => [sat_max(h[0], MAX_EXT), h[1], h[2], h[3]],
        (0x8000_0001, _) => [h[0], 0, h[2] & E1_ECX, h[3]],
        (0x8000_0005, _) | (0x8000_0006, _) | (0x8000_0019, _) | (0x8000_001a, _) => h,
        (0x8000_0007, _) => [0, 0, 0, h[3] & E7_EDX],
        (0x8000_0008, _) => {
            // eax: host phys/linear widths plus GuestPhysAddrSize = phys width capped at 48 (NPT is 4-level).
            let phys = h[0] & 0xff;
            let gp = if phys > 48 { 48 } else { phys };
            let virt = if h[1] & E8_EBX_SSBD != 0 { E8_EBX_VIRT_SSBD } else { 0 };
            [(h[0] & 0xffff) | (gp << 16), (h[1] & E8_EBX) | virt, h[2], 0]
        }
        (0x8000_001d, _) => h,
        (0x8000_0021, _) => [h[0] & E21_EAX, 0, 0, 0],
        _ => [0, 0, 0, 0],
    }
}

/// XSAVE area size (standard format) for the XCR0 components in `xcr0`, from the host's Fn000D_x.
fn xsave_size(hostf: &dyn Fn(u32, u32) -> [u32; 4], xcr0: u64) -> u32 {
    let mut end = 512 + 64; // legacy area + header
    let mut i = 2u32;
    while i < 32 {
        if xcr0 & (1 << i) != 0 {
            let e = hostf(0xd, i);
            let top = e[1] + e[0]; // offset + size
            if top > end { end = top; }
        }
        i += 1;
    }
    end
}

/// The leaves `GET_SUPPORTED_CPUID` enumerates, in order: (function, indexed?).
const LEAVES: &[(u32, bool)] = &[
    (0, false), (1, false), (2, false), (3, false), (4, true), (5, false), (6, false), (7, true), (8, false), (9, false),
    (0xa, false), (0xb, true), (0xc, false), (0xd, true), (0xe, false), (0xf, true), (0x10, true),
    (0x4000_0000, false), (0x4000_0001, false),
    (0x8000_0000, false), (0x8000_0001, false), (0x8000_0002, false), (0x8000_0003, false), (0x8000_0004, false),
    (0x8000_0005, false), (0x8000_0006, false), (0x8000_0007, false), (0x8000_0008, false), (0x8000_0009, false),
    (0x8000_000a, false), (0x8000_000b, false), (0x8000_000c, false), (0x8000_000d, false), (0x8000_000e, false),
    (0x8000_000f, false), (0x8000_0010, false), (0x8000_0011, false), (0x8000_0012, false), (0x8000_0013, false),
    (0x8000_0014, false), (0x8000_0015, false), (0x8000_0016, false), (0x8000_0017, false), (0x8000_0018, false),
    (0x8000_0019, false), (0x8000_001a, false), (0x8000_001b, false), (0x8000_001c, false), (0x8000_001d, true),
    (0x8000_001e, false), (0x8000_001f, false), (0x8000_0020, false), (0x8000_0021, false), (0x8000_0022, false),
];

/// Subleaves enumerated for the indexed leaves.
fn subleaves(function: u32) -> &'static [u32] {
    match function {
        4 | 0xb | 0xf | 0x10 => &[0],
        7 => &[0, 1],
        0xd => &[0, 1, 2],
        _ => &[0],
    }
}

/// `KVM_GET_SUPPORTED_CPUID`: `host(function, index)` executes CPUID on the host.
pub fn supported_cpuid(host: &dyn Fn(u32, u32) -> [u32; 4], o: &Opts) -> Vec<Entry> {
    let mut v = Vec::new();
    for &(f, indexed) in LEAVES {
        if f == 0x8000_001d {
            // Cache topology (Fn8000_001D): pass the host's subleaves until the NULL type, then one NULL entry.
            let mut i = 0u32;
            loop {
                let h = host(f, i);
                if h[0] & 0x1f == 0 || i >= 16 {
                    v.push(Entry::new(f, i, FLAG_SIGNIFICANT_INDEX, [0; 4]));
                    break;
                }
                v.push(Entry::new(f, i, FLAG_SIGNIFICANT_INDEX, mask_leaf(f, i, h, host, o)));
                i += 1;
            }
            continue;
        }
        if indexed {
            for &i in subleaves(f) {
                let r = mask_leaf(f, i, host(f, i), host, o);
                v.push(Entry::new(f, i, FLAG_SIGNIFICANT_INDEX, r));
            }
        } else {
            v.push(Entry::new(f, 0, 0, mask_leaf(f, 0, host(f, 0), host, o)));
        }
    }
    v
}

/// `KVM_GET_EMULATED_CPUID`: nothing is emulated beyond the table (no MOVBE/RDPID/INVPCID emulation).
pub fn emulated_cpuid() -> Vec<Entry> { Vec::new() }

/// Feature-bitmap registers: (function, index, register 0..3, supported-bits mask from `mask_leaf` is used instead).
const FEATURE_REGS: &[(u32, u32, usize)] = &[
    (1, 0, 2), (1, 0, 3), (6, 0, 0), (7, 0, 1), (7, 0, 2), (7, 0, 3), (7, 1, 0), (0xd, 0, 0), (0xd, 1, 0), (0x8000_0001, 0, 2),
    (0x8000_0001, 0, 3), (0x8000_0007, 0, 3), (0x8000_0008, 0, 1), (0x8000_0021, 0, 0),
];

/// One feature bit set by userspace that the host table does not offer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Excess { pub function: u32, pub index: u32, pub reg: usize, pub bits: u32 }

/// Compare a `KVM_SET_CPUID2` table against the supported table: feature bits userspace set that we
/// do not offer. Dynamic bits (OSXSAVE, APIC) are tolerated. Used under a debug knob; the guest can
/// never execute an instruction the hardware lacks, but it must not be *told* about unbacked ones.
pub fn excess_features(set: &[Entry], supported: &[Entry]) -> Vec<Excess> {
    let mut out = Vec::new();
    for e in set {
        let Some(s) = supported.iter().find(|s| s.function == e.function && (s.index == e.index || s.flags & FLAG_SIGNIFICANT_INDEX == 0)) else {
            continue;
        };
        for &(f, i, r) in FEATURE_REGS {
            if f != e.function || i != e.index { continue }
            let mut extra = e.regs()[r] & !s.regs()[r];
            if f == 1 && r == 2 { extra &= !mask::L1_ECX_OSXSAVE; }
            if f == 1 && r == 3 { extra &= !mask::L1_EDX_APIC; }
            if extra != 0 { out.push(Excess { function: f, index: i, reg: r, bits: extra }); }
        }
    }
    out
}

/// May a guest XCR0 of `v` be loaded on a host whose own XCR0 is `host`? x87 always on, AVX only with SSE, and nothing the
/// host kernel does not have enabled itself.
pub fn xcr0_valid(v: u64, host: u64) -> bool {
    v & 1 != 0 && v & !(XCR0_SUPPORTED & host) == 0 && !(v & 4 != 0 && v & 2 == 0)
}

/// Per-vCPU dynamic inputs of the guest CPUID filter.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Dyn {
    /// Initial APIC id (x2APIC id, 32 bits).
    pub apic_id: u32,
    /// Guest CR4.OSXSAVE.
    pub cr4_osxsave: bool,
    /// IA32_APIC_BASE bit 11 (APIC globally enabled).
    pub apic_enabled: bool,
    /// Guest XCR0.
    pub xcr0: u64,
}

/// The guest-visible CPUID: the table set by userspace plus the dynamic fields.
pub struct GuestCpuid<'a> { pub table: &'a [Entry] }

impl<'a> GuestCpuid<'a> {
    fn find(&self, function: u32, index: u32) -> Option<&Entry> {
        self.table.iter().find(|e| e.function == function && (e.flags & FLAG_SIGNIFICANT_INDEX == 0 || e.index == index))
    }

    /// Execute CPUID(function, index) for the guest. AMD semantics: an out-of-range leaf or a missing
    /// subleaf reads as zero (no Intel-style fallback to the highest basic leaf).
    pub fn exec(&self, function: u32, index: u32, d: &Dyn) -> [u32; 4] {
        let base = function & 0xc000_0000;
        let max = match self.find(base, 0) { Some(b) => b.eax, None => return [0; 4] };
        // The 0x4000_0000 base is the signature leaf: its EAX is the highest hypervisor leaf.
        if function > max { return [0; 4]; }
        let Some(e) = self.find(function, index) else { return [0; 4] };
        let mut r = e.regs();
        match function {
            1 => {
                r[1] = (r[1] & 0x00ff_ffff) | ((d.apic_id & 0xff) << 24);
                if r[2] & mask::L1_ECX_OSXSAVE != 0 || r[2] & (1 << 26) != 0 {
                    r[2] = (r[2] & !mask::L1_ECX_OSXSAVE) | if d.cr4_osxsave { mask::L1_ECX_OSXSAVE } else { 0 };
                }
                if !d.apic_enabled { r[3] &= !mask::L1_EDX_APIC; }
            }
            0xb => r[3] = d.apic_id,
            0xd if index == 0 => {
                // EBX: bytes needed for the XCR0 the guest enabled (x87, SSE, AVX: 512+64 header, +256 YMM_Hi128).
                let x = d.xcr0 & XCR0_SUPPORTED;
                r[1] = 576 + if x & 4 != 0 { 256 } else { 0 };
            }
            0x8000_001e => r[0] = d.apic_id,
            _ => {}
        }
        r
    }
}
