//! SVM feature detection from CPUID (APM Vol. 2 15.4, Vol. 3 CPUID Fn8000_000A) and VM_CR.

/// CPUID Fn8000_0001 ECX bit 2: SVM supported.
pub const EXT1_ECX_SVM: u32 = 1 << 2;
/// VM_CR (MSR C001_0114) bit 4: SVM disabled by firmware.
pub const VM_CR_SVMDIS: u64 = 1 << 4;
/// VM_CR bit 3: SVMDIS is locked (SVM_KEY).
pub const VM_CR_LOCK: u64 = 1 << 3;

pub const MSR_VM_CR: u32 = 0xC001_0114;
pub const MSR_VM_HSAVE_PA: u32 = 0xC001_0117;
pub const MSR_EFER: u32 = 0xC000_0080;
pub const EFER_SVME: u64 = 1 << 12;
pub const MSR_TSC_RATIO: u32 = 0xC000_0104;

/// Fn8000_000A EDX feature bits.
pub mod feat {
    pub const NP: u32 = 1 << 0;
    pub const LBR_VIRT: u32 = 1 << 1;
    pub const SVML: u32 = 1 << 2;
    pub const NRIPS: u32 = 1 << 3;
    pub const TSC_RATE_MSR: u32 = 1 << 4;
    pub const VMCB_CLEAN: u32 = 1 << 5;
    pub const FLUSH_BY_ASID: u32 = 1 << 6;
    pub const DECODE_ASSISTS: u32 = 1 << 7;
    pub const PAUSE_FILTER: u32 = 1 << 10;
    pub const PAUSE_FILTER_THRESHOLD: u32 = 1 << 12;
    pub const AVIC: u32 = 1 << 13;
    pub const VMSAVE_VIRT: u32 = 1 << 15;
    pub const VGIF: u32 = 1 << 16;
    pub const GMET: u32 = 1 << 17;
    pub const X2AVIC: u32 = 1 << 18;
    pub const SSS_CHECK: u32 = 1 << 19;
    pub const SPEC_CTRL: u32 = 1 << 20;
    pub const ROGPT: u32 = 1 << 21;
    pub const HOST_MCE_OVERRIDE: u32 = 1 << 23;
    pub const TLBI_CTL: u32 = 1 << 24;
    pub const VNMI: u32 = 1 << 25;
    pub const IBS_VIRT: u32 = 1 << 26;
    pub const EXT_LVT_OFFSET_FAULT_CHG: u32 = 1 << 27;
    pub const VMCB_ADDR_CHK_CHG: u32 = 1 << 28;

    /// (bit, name) for logging, in bit order.
    pub const NAMES: &[(u32, &str)] = &[
        (NP, "npt"), (LBR_VIRT, "lbrv"), (SVML, "svm_lock"), (NRIPS, "nrip_save"),
        (TSC_RATE_MSR, "tsc_scale"), (VMCB_CLEAN, "vmcb_clean"), (FLUSH_BY_ASID, "flushbyasid"),
        (DECODE_ASSISTS, "decodeassists"), (PAUSE_FILTER, "pausefilter"),
        (PAUSE_FILTER_THRESHOLD, "pfthreshold"), (AVIC, "avic"), (VMSAVE_VIRT, "v_vmsave_vmload"),
        (VGIF, "vgif"), (GMET, "gmet"), (X2AVIC, "x2avic"), (SSS_CHECK, "sss_check"),
        (SPEC_CTRL, "v_spec_ctrl"), (ROGPT, "rogpt"), (HOST_MCE_OVERRIDE, "host_mce_override"),
        (TLBI_CTL, "tlbictl"), (VNMI, "vnmi"), (IBS_VIRT, "ibs_virt"),
        (EXT_LVT_OFFSET_FAULT_CHG, "extlvt_fault_chg"), (VMCB_ADDR_CHK_CHG, "vmcb_addr_chk"),
    ];
}

/// Why SVM is not usable on this CPU.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SvmUnavail {
    /// CPUID Fn8000_0001 ECX[2] clear (or the leaf is missing).
    NoSvm,
    /// Fn8000_000A is not implemented.
    NoLeaf,
    /// Firmware set VM_CR.SVMDIS.
    DisabledByFirmware { locked: bool },
    /// Nested paging is required by this host.
    NoNpt,
    /// Fn8000_000A reports no ASIDs or a zero revision.
    BadLeaf,
}

/// The raw CPUID/MSR inputs of the probe.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SvmRaw {
    /// Fn8000_0000 EAX (max extended leaf).
    pub max_ext_leaf: u32,
    /// Fn8000_0001 ECX.
    pub ext1_ecx: u32,
    pub eax: u32,
    pub ebx: u32,
    pub edx: u32,
    pub vm_cr: u64,
}

/// Parsed SVM capabilities of one CPU.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SvmCaps {
    pub revision: u8,
    /// Number of ASIDs (ASID 0 is the host, so guests get 1..nasid).
    pub nasid: u32,
    pub features: u32,
    /// VM_CR as read (SVMDIS clear when this is Ok).
    pub vm_cr: u64,
}

impl SvmCaps {
    pub fn parse(r: &SvmRaw) -> Result<SvmCaps, SvmUnavail> {
        if r.max_ext_leaf < 0x8000_0001 || r.ext1_ecx & EXT1_ECX_SVM == 0 { return Err(SvmUnavail::NoSvm); }
        if r.max_ext_leaf < 0x8000_000A { return Err(SvmUnavail::NoLeaf); }
        if r.vm_cr & VM_CR_SVMDIS != 0 {
            return Err(SvmUnavail::DisabledByFirmware { locked: r.vm_cr & VM_CR_LOCK != 0 });
        }
        let revision = (r.eax & 0xff) as u8;
        if revision == 0 || r.ebx == 0 { return Err(SvmUnavail::BadLeaf); }
        if r.edx & feat::NP == 0 { return Err(SvmUnavail::NoNpt); }
        Ok(SvmCaps { revision, nasid: r.ebx, features: r.edx, vm_cr: r.vm_cr })
    }
    pub fn has(&self, f: u32) -> bool { self.features & f == f }
    /// Highest ASID a guest may use (ASIDs are 1..nasid-1).
    pub fn max_guest_asid(&self) -> u32 { self.nasid.saturating_sub(1) }
    /// Feature names present, in bit order.
    pub fn names(&self) -> impl Iterator<Item = &'static str> + '_ {
        feat::NAMES.iter().filter(move |(b, _)| self.features & b != 0).map(|(_, n)| *n)
    }
}
