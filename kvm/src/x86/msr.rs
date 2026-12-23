//! Guest MSR model of the x86 KVM host (AMD SVM): which MSRs exist, where they live, the validation
//! of EFER/PAT, and the software-backed store (MTRR, MCE banks, HWCR/DE_CFG/OSVW/PATCH_LEVEL,
//! SPEC_CTRL/PRED_CMD/ARCH_CAPABILITIES, PMU RAZ/WI). Unknown MSRs raise #GP. Orch design svm.md D5/D6.
//!
//! Sources: AMD APM Vol. 2 sec. 3.2.x (EFER, PAT), 7.7 (MTRR), 9.3 (MCA), 3.2.x HWCR/DE_CFG, 11
//! (OSVW), Speculation Control white paper (SPEC_CTRL/PRED_CMD). Linux KVM's lists
//! (`tests/golden/kvm-x86/zen4/kvm-msr-*.txt`) are the cross-check, not a source.
use super::cpuid::{Entry, FLAG_SIGNIFICANT_INDEX};
use alloc::vec::Vec;

pub const MSR_TSC: u32 = 0x10;
pub const MSR_TSC_ADJUST: u32 = 0x3b;
pub const MSR_APIC_BASE: u32 = 0x1b;
pub const MSR_PATCH_LEVEL: u32 = 0x8b;
pub const MSR_SPEC_CTRL: u32 = 0x48;
pub const MSR_PRED_CMD: u32 = 0x49;
pub const MSR_ARCH_CAPABILITIES: u32 = 0x10a;
pub const MSR_MTRRCAP: u32 = 0xfe;
pub const MSR_MCG_CAP: u32 = 0x179;
pub const MSR_MCG_STATUS: u32 = 0x17a;
pub const MSR_MCG_CTL: u32 = 0x17b;
pub const MSR_SYSENTER_CS: u32 = 0x174;
pub const MSR_SYSENTER_ESP: u32 = 0x175;
pub const MSR_SYSENTER_EIP: u32 = 0x176;
pub const MSR_DEBUGCTL: u32 = 0x1d9;
pub const MSR_PAT: u32 = 0x277;
pub const MSR_MTRR_DEF_TYPE: u32 = 0x2ff;
pub const MSR_TSC_DEADLINE: u32 = 0x6e0;
pub const MSR_EFER: u32 = 0xc000_0080;
pub const MSR_STAR: u32 = 0xc000_0081;
pub const MSR_LSTAR: u32 = 0xc000_0082;
pub const MSR_CSTAR: u32 = 0xc000_0083;
pub const MSR_SFMASK: u32 = 0xc000_0084;
pub const MSR_FS_BASE: u32 = 0xc000_0100;
pub const MSR_GS_BASE: u32 = 0xc000_0101;
pub const MSR_KERNEL_GS_BASE: u32 = 0xc000_0102;
pub const MSR_TSC_AUX: u32 = 0xc000_0103;
pub const MSR_HWCR: u32 = 0xc001_0015;
pub const MSR_OSVW_ID_LENGTH: u32 = 0xc001_0140;
pub const MSR_OSVW_STATUS: u32 = 0xc001_0141;
pub const MSR_DE_CFG: u32 = 0xc001_1029;
/// AMD VIRT_SPEC_CTRL (hypervisor-emulated SSBD for guests without SPEC_CTRL.SSBD): bit 2 only.
pub const MSR_VIRT_SPEC_CTRL: u32 = 0xc001_011f;
/// Old and new KVM paravirtual clock MSRs.
pub const MSR_KVM_WALL_CLOCK: u32 = 0x11;
pub const MSR_KVM_SYSTEM_TIME: u32 = 0x12;
pub const MSR_KVM_WALL_CLOCK_NEW: u32 = 0x4b56_4d00;
pub const MSR_KVM_SYSTEM_TIME_NEW: u32 = 0x4b56_4d01;

pub const EFER_SCE: u64 = 1 << 0;
pub const EFER_LME: u64 = 1 << 8;
pub const EFER_LMA: u64 = 1 << 10;
pub const EFER_NXE: u64 = 1 << 11;
pub const EFER_FFXSR: u64 = 1 << 14;
pub const PAT_RESET: u64 = 0x0007_0406_0007_0406;
pub const HWCR_MC_STATUS_WR_EN: u64 = 1 << 18;
/// DE_CFG bit 1: LFENCE is dispatch-serialising (the only bit offered).
pub const DE_CFG_LFENCE_SERIALIZE: u64 = 1 << 1;
pub const SPEC_CTRL_IBRS: u64 = 1 << 0;
pub const SPEC_CTRL_STIBP: u64 = 1 << 1;
pub const SPEC_CTRL_SSBD: u64 = 1 << 2;
pub const SPEC_CTRL_PSFD: u64 = 1 << 7;
pub const PRED_CMD_IBPB: u64 = 1;
/// ARCH_CAPABILITIES bits claimed (all "not affected / hardware mitigation present" statements that hold on every
/// SVM host we accept): RDCL_NO, SKIP_VMENTRY_L1DFLUSH, MDS_NO, PSCHANGE_MC_NO. Later bits (RFDS/TSA/GDS...) would
/// need per-model evidence and are not claimed.
pub const ARCH_CAP_SUPPORTED: u64 = (1 << 0) | (1 << 3) | (1 << 5) | (1 << 6);
pub const MTRRCAP_VALUE: u64 = 8 | (1 << 8) | (1 << 10); // 8 variable ranges, fixed ranges, WC
pub const MCG_CTL_P: u64 = 1 << 8;
pub const MAX_MCE_BANKS: u64 = 32;
pub const DEFAULT_MCE_BANKS: u64 = 10;

/// The MSR faulted (#GP(0)) or lives outside the store.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MsrErr {
    Gp,
    /// Not held by `MsrFile`: the backend handles it (VMCB field, LAPIC, clock, ...).
    Elsewhere(Route),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Route {
    /// A VMCB save-area field or a hardware-switched MSR.
    Vmcb,
    /// EFER (validated by `validate_efer`, lives in the VMCB).
    Efer,
    /// IA32_PAT (validated by `validate_pat`, VMCB g_pat).
    Pat,
    ApicBase,
    X2Apic,
    TscDeadline,
    Tsc,
    TscAdjust,
    PvClock,
}

/// Classify an MSR the backend holds itself.
pub fn route(idx: u32) -> Option<Route> {
    Some(match idx {
        MSR_EFER => Route::Efer,
        MSR_PAT => Route::Pat,
        MSR_STAR | MSR_LSTAR | MSR_CSTAR | MSR_SFMASK | MSR_FS_BASE | MSR_GS_BASE | MSR_KERNEL_GS_BASE | MSR_TSC_AUX
        | MSR_SYSENTER_CS | MSR_SYSENTER_ESP | MSR_SYSENTER_EIP | MSR_DEBUGCTL => Route::Vmcb,
        MSR_APIC_BASE => Route::ApicBase,
        0x800..=0x8ff => Route::X2Apic,
        MSR_TSC_DEADLINE => Route::TscDeadline,
        MSR_TSC => Route::Tsc,
        MSR_TSC_ADJUST => Route::TscAdjust,
        MSR_KVM_WALL_CLOCK | MSR_KVM_SYSTEM_TIME | MSR_KVM_WALL_CLOCK_NEW | MSR_KVM_SYSTEM_TIME_NEW => Route::PvClock,
        _ => return None,
    })
}

/// PMU MSRs that read as zero and ignore writes (D5: no guest PMU, but QEMU still writes the K7 counters).
pub fn is_pmu_raz_wi(idx: u32) -> bool {
    matches!(idx,
        0xc001_0000..=0xc001_0007 // K7 EVNTSEL0-3, PERFCTR0-3
        | 0xc001_0200..=0xc001_020b // F15h core PERF_CTL/CTR 0-5
        | 0xc000_0300..=0xc000_0303) // PerfCntrGlobal STATUS/CTL/STATUS_CLR/STATUS_SET
}

/// Guest-visible features the store keys off (derived from the guest CPUID table).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MsrFeatures {
    pub nx: bool,
    pub ffxsr: bool,
    pub lm: bool,
    pub mtrr: bool,
    pub osvw: bool,
    pub ibrs: bool,
    pub ibpb: bool,
    pub stibp: bool,
    pub ssbd: bool,
    pub psfd: bool,
    pub virt_ssbd: bool,
    pub arch_cap: bool,
    pub rdtscp: bool,
    /// SPEC_CTRL bits the host CPU has (`limit_to_host`): userspace may set them whatever the guest's CPUID says.
    pub host_spec: u64,
    /// MAXPHYADDR the guest sees (Fn8000_0008 EAX[7:0]).
    pub phys_bits: u8,
}

impl MsrFeatures {
    pub fn from_cpuid(table: &[Entry]) -> MsrFeatures {
        let find = |f: u32, i: u32| table.iter().find(|e| e.function == f && (e.flags & FLAG_SIGNIFICANT_INDEX == 0 || e.index == i));
        let mut m = MsrFeatures { phys_bits: 36, ..Default::default() };
        if let Some(e) = find(1, 0) { m.mtrr = e.edx & (1 << 12) != 0; }
        if let Some(e) = find(7, 0) { m.arch_cap = e.edx & (1 << 29) != 0; }
        if let Some(e) = find(0x8000_0001, 0) {
            m.nx = e.edx & (1 << 20) != 0;
            m.ffxsr = e.edx & (1 << 25) != 0;
            m.rdtscp = e.edx & (1 << 27) != 0;
            m.lm = e.edx & (1 << 29) != 0;
            m.osvw = e.ecx & (1 << 9) != 0;
        }
        if let Some(e) = find(0x8000_0008, 0) {
            m.phys_bits = (e.eax & 0xff) as u8;
            m.ibpb = e.ebx & (1 << 12) != 0;
            m.ibrs = e.ebx & (1 << 14) != 0;
            m.stibp = e.ebx & (1 << 15) != 0;
            m.ssbd = e.ebx & (1 << 24) != 0;
            m.psfd = e.ebx & (1 << 28) != 0;
            m.virt_ssbd = e.ebx & (1 << 25) != 0;
        }
        m
    }

    /// Drop the speculation controls the host CPU does not have (`ebx` = the host's Fn8000_0008 EBX).
    pub fn limit_to_host(&mut self, ebx: u32) {
        self.ibpb &= ebx & (1 << 12) != 0;
        self.ibrs &= ebx & (1 << 14) != 0;
        self.stibp &= ebx & (1 << 15) != 0;
        self.ssbd &= ebx & (1 << 24) != 0;
        self.psfd &= ebx & (1 << 28) != 0;
        self.virt_ssbd &= ebx & (1 << 24) != 0; // the host turns it into SPEC_CTRL.SSBD
        self.host_spec = [(14, SPEC_CTRL_IBRS), (15, SPEC_CTRL_STIBP), (24, SPEC_CTRL_SSBD), (28, SPEC_CTRL_PSFD)].iter()
            .fold(0, |m, &(b, v)| if ebx & (1 << b) != 0 { m | v } else { m });
    }

    fn spec_ctrl_mask(&self) -> u64 {
        (if self.ibrs { SPEC_CTRL_IBRS } else { 0 }) | (if self.stibp { SPEC_CTRL_STIBP } else { 0 })
            | (if self.ssbd { SPEC_CTRL_SSBD } else { 0 }) | (if self.psfd { SPEC_CTRL_PSFD } else { 0 })
    }
}

/// IA32_PAT: every byte must be a valid memory type (0, 1, 4, 5, 6, 7).
pub fn validate_pat(v: u64) -> bool {
    (0..8).all(|i| matches!((v >> (i * 8)) & 0xff, 0 | 1 | 4 | 5 | 6 | 7))
}

/// MTRR memory type (0 UC, 1 WC, 4 WT, 5 WP, 6 WB).
fn mtrr_type_ok(t: u64) -> bool { matches!(t, 0 | 1 | 4 | 5 | 6) }

/// EFER write. Returns the value to store, or None for #GP. A guest write cannot change LMA
/// (hardware owns it) nor LME while paging is on; host-initiated writes set the value as given.
pub fn validate_efer(new: u64, old: u64, cr0_pg: bool, host_initiated: bool, f: &MsrFeatures) -> Option<u64> {
    let mut allowed = EFER_SCE;
    if f.lm { allowed |= EFER_LME | EFER_LMA; }
    if f.nx { allowed |= EFER_NXE; }
    if f.ffxsr { allowed |= EFER_FFXSR; }
    // SVME, LMSLE, TCE, AIBRSE, UAIE are reserved: SVM is hidden, the rest are not virtualised (cpuid.rs).
    if new & !allowed != 0 { return None; }
    if host_initiated { return Some(new); }
    if (new ^ old) & EFER_LME != 0 && cr0_pg { return None; }
    Some((new & !EFER_LMA) | (old & EFER_LMA))
}

/// What a write asks the backend to do besides updating the store.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Effect {
    None,
    /// PRED_CMD.IBPB: issue an IBPB on the host.
    Ibpb,
}

/// Host values the store starts from.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct HostMsrs {
    pub patch_level: u64,
    pub osvw_length: u64,
    pub osvw_status: u64,
}

/// Software-backed per-vCPU MSRs.
#[derive(Clone, Debug)]
pub struct MsrFile {
    pub mtrr_def_type: u64,
    /// 64K (0x250), 16K (0x258, 0x259), 4K (0x268..=0x26f).
    pub mtrr_fixed: [u64; 11],
    pub mtrr_var: [[u64; 2]; 8],
    pub mcg_cap: u64,
    pub mcg_status: u64,
    pub mcg_ctl: u64,
    /// CTL, STATUS, ADDR, MISC per bank.
    pub banks: Vec<[u64; 4]>,
    pub hwcr: u64,
    pub de_cfg: u64,
    pub osvw_length: u64,
    pub osvw_status: u64,
    pub patch_level: u64,
    pub spec_ctrl: u64,
    pub virt_spec_ctrl: u64,
    pub arch_cap: u64,
}

impl MsrFile {
    pub fn new(h: &HostMsrs) -> MsrFile {
        let mut m = MsrFile {
            mtrr_def_type: 0, mtrr_fixed: [0; 11], mtrr_var: [[0; 2]; 8], mcg_cap: 0, mcg_status: 0, mcg_ctl: !0,
            banks: Vec::new(), hwcr: 0, de_cfg: DE_CFG_LFENCE_SERIALIZE, osvw_length: h.osvw_length,
            osvw_status: h.osvw_status, patch_level: h.patch_level, spec_ctrl: 0, virt_spec_ctrl: 0, arch_cap: ARCH_CAP_SUPPORTED,
        };
        let _ = m.setup_mce(MCG_CTL_P | DEFAULT_MCE_BANKS);
        m
    }

    /// `KVM_X86_SETUP_MCE`: bank count (7:0) and MCG_CTL_P are the only bits offered (no SER_P/CMCI/LMCE).
    pub fn setup_mce(&mut self, cap: u64) -> Result<(), ()> {
        let n = cap & 0xff;
        if n > MAX_MCE_BANKS || cap & !(0xff | MCG_CTL_P) != 0 { return Err(()); }
        self.mcg_cap = cap;
        self.banks = (0..n).map(|_| [!0, 0, 0, 0]).collect();
        Ok(())
    }

    /// `KVM_X86_GET_MCE_CAP_SUPPORTED`.
    pub fn mce_cap_supported() -> u64 { MCG_CTL_P | MAX_MCE_BANKS }

    fn fixed_slot(idx: u32) -> Option<usize> {
        match idx { 0x250 => Some(0), 0x258 => Some(1), 0x259 => Some(2), 0x268..=0x26f => Some(3 + (idx - 0x268) as usize), _ => None }
    }

    /// KVM_GET_MSRS. As on Linux it does not depend on the guest's CPUID for the speculation controls: QEMU saves every MSR
    /// of the index list and stops with an assertion on one that fails.
    pub fn read_host(&self, idx: u32, f: &MsrFeatures) -> Result<u64, MsrErr> {
        match idx {
            MSR_SPEC_CTRL => Ok(self.spec_ctrl),
            MSR_VIRT_SPEC_CTRL => Ok(self.virt_spec_ctrl),
            _ => self.read(idx, f),
        }
    }

    pub fn read(&self, idx: u32, f: &MsrFeatures) -> Result<u64, MsrErr> {
        if let Some(r) = route(idx) { return Err(MsrErr::Elsewhere(r)); }
        if is_pmu_raz_wi(idx) { return Ok(0); }
        match idx {
            MSR_PATCH_LEVEL => Ok(self.patch_level),
            MSR_SPEC_CTRL if f.spec_ctrl_mask() != 0 => Ok(self.spec_ctrl),
            MSR_VIRT_SPEC_CTRL if f.virt_ssbd => Ok(self.virt_spec_ctrl),
            MSR_ARCH_CAPABILITIES if f.arch_cap => Ok(self.arch_cap),
            MSR_HWCR => Ok(self.hwcr),
            MSR_DE_CFG => Ok(self.de_cfg),
            MSR_OSVW_ID_LENGTH if f.osvw => Ok(self.osvw_length),
            MSR_OSVW_STATUS if f.osvw => Ok(self.osvw_status),
            MSR_MCG_CAP => Ok(self.mcg_cap),
            MSR_MCG_STATUS => Ok(self.mcg_status),
            MSR_MCG_CTL if self.mcg_cap & MCG_CTL_P != 0 => Ok(self.mcg_ctl),
            0x400..=0x5ff => {
                let b = ((idx - 0x400) / 4) as usize;
                self.banks.get(b).map(|x| x[((idx - 0x400) % 4) as usize]).ok_or(MsrErr::Gp)
            }
            MSR_MTRRCAP if f.mtrr => Ok(MTRRCAP_VALUE),
            MSR_MTRR_DEF_TYPE if f.mtrr => Ok(self.mtrr_def_type),
            0x200..=0x20f if f.mtrr => Ok(self.mtrr_var[((idx - 0x200) / 2) as usize][((idx - 0x200) % 2) as usize]),
            _ => match Self::fixed_slot(idx) {
                Some(s) if f.mtrr => Ok(self.mtrr_fixed[s]),
                _ => Err(MsrErr::Gp),
            },
        }
    }

    pub fn write(&mut self, idx: u32, v: u64, host_initiated: bool, f: &MsrFeatures) -> Result<Effect, MsrErr> {
        if let Some(r) = route(idx) { return Err(MsrErr::Elsewhere(r)); }
        if is_pmu_raz_wi(idx) { return Ok(Effect::None); }
        match idx {
            MSR_PATCH_LEVEL => { if host_initiated { self.patch_level = v; } }
            MSR_SPEC_CTRL if f.spec_ctrl_mask() != 0 || host_initiated => {
                if v & !(f.spec_ctrl_mask() | if host_initiated { f.host_spec } else { 0 }) != 0 { return Err(MsrErr::Gp); }
                self.spec_ctrl = v;
            }
            MSR_VIRT_SPEC_CTRL if f.virt_ssbd || host_initiated => {
                if v & !(if f.virt_ssbd { SPEC_CTRL_SSBD } else { f.host_spec & SPEC_CTRL_SSBD }) != 0 { return Err(MsrErr::Gp); }
                self.virt_spec_ctrl = v;
            }
            MSR_PRED_CMD if f.ibpb => {
                if v & !PRED_CMD_IBPB != 0 { return Err(MsrErr::Gp); }
                if v & PRED_CMD_IBPB != 0 { return Ok(Effect::Ibpb); }
            }
            // Like Linux: userspace may always restore it (QEMU puts it from the feature list whatever CPUID says).
            MSR_ARCH_CAPABILITIES if f.arch_cap || host_initiated => {
                if !host_initiated || v & !ARCH_CAP_SUPPORTED != 0 { return Err(MsrErr::Gp); }
                self.arch_cap = v;
            }
            MSR_HWCR => {
                // Bits 3 (INVD->WBINVD), 6 (flush filter disable), 8 are accepted and ignored; McStatusWrEn is kept.
                let v = v & !((1 << 3) | (1 << 6) | (1 << 8));
                if v & !HWCR_MC_STATUS_WR_EN != 0 { return Err(MsrErr::Gp); }
                self.hwcr = v;
            }
            MSR_DE_CFG => {
                if v & !DE_CFG_LFENCE_SERIALIZE != 0 { return Err(MsrErr::Gp); }
                self.de_cfg = v;
            }
            MSR_OSVW_ID_LENGTH | MSR_OSVW_STATUS if f.osvw && host_initiated => {
                if idx == MSR_OSVW_ID_LENGTH { self.osvw_length = v } else { self.osvw_status = v }
            }
            MSR_MCG_CAP => { if !host_initiated || v != self.mcg_cap { return Err(MsrErr::Gp); } }
            MSR_MCG_STATUS => self.mcg_status = if host_initiated { v } else { v & 7 },
            MSR_MCG_CTL if self.mcg_cap & MCG_CTL_P != 0 => {
                if v != 0 && v != !0 { return Err(MsrErr::Gp); }
                self.mcg_ctl = v;
            }
            0x400..=0x5ff => {
                let b = ((idx - 0x400) / 4) as usize;
                let r = ((idx - 0x400) % 4) as usize;
                let mc_wr = self.hwcr & HWCR_MC_STATUS_WR_EN != 0;
                let Some(bank) = self.banks.get_mut(b) else { return Err(MsrErr::Gp) };
                if r == 0 && !host_initiated && v != 0 && v != !0 { return Err(MsrErr::Gp); }
                if r == 1 && v != 0 && !host_initiated && !mc_wr { return Err(MsrErr::Gp); }
                bank[r] = v;
            }
            MSR_MTRR_DEF_TYPE if f.mtrr => {
                if v & !0xcff != 0 || !mtrr_type_ok(v & 0xff) { return Err(MsrErr::Gp); }
                self.mtrr_def_type = v;
            }
            MSR_MTRRCAP if f.mtrr => { if v != MTRRCAP_VALUE || !host_initiated { return Err(MsrErr::Gp); } }
            0x200..=0x20f if f.mtrr => {
                let n = ((idx - 0x200) / 2) as usize;
                let hi = if f.phys_bits >= 64 { 0 } else { !0u64 << f.phys_bits };
                if idx & 1 == 0 {
                    if v & 0xf00 != 0 || !mtrr_type_ok(v & 0xff) || v & hi != 0 { return Err(MsrErr::Gp); }
                    self.mtrr_var[n][0] = v;
                } else {
                    if v & 0x7ff != 0 || v & hi != 0 { return Err(MsrErr::Gp); }
                    self.mtrr_var[n][1] = v;
                }
            }
            _ => match Self::fixed_slot(idx) {
                Some(s) if f.mtrr => {
                    if (0..8).any(|i| !mtrr_type_ok((v >> (i * 8)) & 0xff)) { return Err(MsrErr::Gp); }
                    self.mtrr_fixed[s] = v;
                }
                _ => return Err(MsrErr::Gp),
            },
        }
        Ok(Effect::None)
    }
}

/// Options of the MSR index list.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct IndexOpts {
    /// In-kernel LAPIC: TSC_DEADLINE is offered.
    pub lapic_in_kernel: bool,
    /// The host can set SPEC_CTRL.SSBD: VIRT_SPEC_CTRL is emulated and listed.
    pub virt_ssbd: bool,
}

/// `KVM_GET_MSR_INDEX_LIST`: MSRs userspace saves/restores (and so may set). Everything here is accepted by
/// `route`/`MsrFile`. MTRR, MCE banks and OSVW are served but not listed (QEMU sets MTRR and MCE from its own state).
pub fn msr_index_list(o: &IndexOpts) -> Vec<u32> {
    let mut v: Vec<u32> = [
        MSR_SYSENTER_CS, MSR_SYSENTER_ESP, MSR_SYSENTER_EIP, MSR_STAR, MSR_LSTAR, MSR_CSTAR, MSR_SFMASK, MSR_KERNEL_GS_BASE,
        MSR_TSC, MSR_TSC_ADJUST, MSR_PAT, MSR_TSC_AUX, MSR_SPEC_CTRL, MSR_DEBUGCTL, MSR_HWCR, MSR_PATCH_LEVEL, MSR_ARCH_CAPABILITIES,
        MSR_MCG_STATUS, MSR_MCG_CTL, MSR_KVM_WALL_CLOCK, MSR_KVM_SYSTEM_TIME, MSR_KVM_WALL_CLOCK_NEW, MSR_KVM_SYSTEM_TIME_NEW,
    ].to_vec();
    v.extend(0xc001_0000..=0xc001_0007u32);
    v.extend(0xc001_0200..=0xc001_020bu32);
    v.extend(0xc000_0300..=0xc000_0303u32);
    if o.lapic_in_kernel { v.push(MSR_TSC_DEADLINE); }
    if o.virt_ssbd { v.push(MSR_VIRT_SPEC_CTRL); }
    v.sort_unstable();
    v
}

/// `KVM_GET_MSR_FEATURE_INDEX_LIST`.
pub fn msr_feature_list() -> [u32; 3] { [MSR_DE_CFG, MSR_PATCH_LEVEL, MSR_ARCH_CAPABILITIES] }

/// `KVM_GET_MSRS` on /dev/kvm: the system-wide value of a feature MSR.
pub fn feature_msr(idx: u32, h: &HostMsrs) -> Option<u64> {
    match idx {
        MSR_DE_CFG => Some(DE_CFG_LFENCE_SERIALIZE),
        MSR_PATCH_LEVEL => Some(h.patch_level),
        MSR_ARCH_CAPABILITIES => Some(ARCH_CAP_SUPPORTED),
        _ => None,
    }
}
