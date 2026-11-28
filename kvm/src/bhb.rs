//! Spectre-BHB mitigation choice for the guest-exit path (mirrors Linux `spectre_bhb`).
//!
//! Pure decision logic over MIDR_EL1 / ID_AA64ISAR2_EL1 / ID_AA64PFR0_EL1 /
//! ID_AA64MMFR1_EL1; the exit path in `switch.s` acts on the chosen mode word.

/// Mode word values read by `kvm_exit_common`.
pub const MODE_NONE: u32 = 0;
pub const MODE_LOOP: u32 = 1;
pub const MODE_CLRBHB: u32 = 2;
pub const MODE_SMC: u32 = 3;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mitigation {
    /// Hardware is not affected / mitigates itself (CSV2 = 3 or ECBHB).
    None,
    /// CLRBHB instruction (FEAT_CLRBHB).
    Clrbhb,
    /// Branch loop of `k` iterations.
    Loop(u32),
    /// SMCCC_ARCH_WORKAROUND_3 firmware call.
    Smc,
    /// Affected, but nothing available: logged by the caller.
    Unmitigated,
}

impl Mitigation {
    pub fn mode(self) -> u32 {
        match self {
            Mitigation::None | Mitigation::Unmitigated => MODE_NONE,
            Mitigation::Loop(_) => MODE_LOOP,
            Mitigation::Clrbhb => MODE_CLRBHB,
            Mitigation::Smc => MODE_SMC,
        }
    }
    pub fn loop_k(self) -> u32 {
        if let Mitigation::Loop(k) = self { k } else { 0 }
    }
}

pub const IMPL_ARM: u32 = 0x41;

pub fn midr_implementer(midr: u64) -> u32 { ((midr >> 24) & 0xff) as u32 }
pub fn midr_part(midr: u64) -> u32 { ((midr >> 4) & 0xfff) as u32 }

/// Loop count per core, as Linux `spectre_bhb_loop_affected`; `None` = unknown core.
pub fn loop_k(midr: u64) -> Option<u32> {
    if midr_implementer(midr) != IMPL_ARM { return None; }
    match midr_part(midr) {
        0xd0b | 0xd0c => Some(24), // A76, N1
        0xd0d => Some(32), // A77
        0xd41 | 0xd42 | 0xd4b | 0xd44 | 0xd4c => Some(32), // A78, A78AE, A78C, X1, X1C
        0xd47 | 0xd48 | 0xd40 => Some(32), // A710, X2, V1
        _ => None,
    }
}

pub fn has_clrbhb(isar2: u64) -> bool { (isar2 >> 28) & 0xf != 0 }
pub fn csv2(pfr0: u64) -> u32 { ((pfr0 >> 56) & 0xf) as u32 }
pub fn has_ecbhb(mmfr1: u64) -> bool { (mmfr1 >> 60) & 0xf != 0 }

/// Choose once at boot. `smc_wa3`: firmware advertises SMCCC_ARCH_WORKAROUND_3.
pub fn select(midr: u64, isar2: u64, pfr0: u64, mmfr1: u64, smc_wa3: bool) -> Mitigation {
    if has_ecbhb(mmfr1) || csv2(pfr0) >= 3 { return Mitigation::None; }
    if has_clrbhb(isar2) { return Mitigation::Clrbhb; }
    if let Some(k) = loop_k(midr) { return Mitigation::Loop(k); }
    if smc_wa3 { return Mitigation::Smc; }
    Mitigation::Unmitigated
}
