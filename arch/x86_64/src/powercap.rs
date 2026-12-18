//! Read-only RAPL energy counters and package/core C-state residency MSRs.
//!
//! Serves `/sys/class/powercap/intel-rapl:*` (servers/sysfs, through
//! [`arch_powercap_domains`] / [`arch_powercap_energy_uj`]) with the Linux ABI
//! (`name`, `energy_uj`, `max_energy_range_uj`), and the allowlisted MSR read
//! `kapi_rdmsr_allowed` that module drivers (intel_pmc_core) use for the
//! residency counters. Nothing here writes an MSR, so there are no power-limit
//! files. Where the MSRs do not exist (QEMU TCG, most VMs, non-Intel CPUs) the
//! domain list is empty and the sysfs tree has no powercap entries.

use core::sync::atomic::{AtomicU64, Ordering};

use crate::cpufreq::rdmsr_safe;

const MSR_RAPL_POWER_UNIT: u32 = 0x606;
const MSR_PKG_ENERGY: u32 = 0x611;
const MSR_PP0_ENERGY: u32 = 0x639;
const MSR_PP1_ENERGY: u32 = 0x641;
const MSR_PSYS_ENERGY: u32 = 0x64D;

/// MSRs `rdmsr_allowed` may read (package/core C-state residency, C-state config, RAPL).
const ALLOWED: &[u32] = &[
    0x60D, 0x3F8, 0x3F9, 0x3FA, 0x630, 0x631, 0x632, // package C2, C3, C6, C7, C8, C9, C10
    0x3FC, 0x3FD, 0x3FE,                             // core C3, C6, C7
    0xE2, 0x1FC,                                     // PKG_CST_CONFIG_CONTROL, POWER_CTL
    MSR_RAPL_POWER_UNIT, MSR_PKG_ENERGY, MSR_PP0_ENERGY, MSR_PP1_ENERGY, MSR_PSYS_ENERGY,
];

const EPERM: i64 = -1;
const EIO: i64 = -5;
const EINVAL: i64 = -22;

/// Energy status unit (bits 12:8 of `MSR_RAPL_POWER_UNIT`) + 1; 0 = not probed, u64::MAX = absent.
static UNIT: AtomicU64 = AtomicU64::new(0);

fn is_intel() -> bool {
    let r = core::arch::x86_64::__cpuid_count(0, 0);
    (r.ebx, r.edx, r.ecx) == (0x756e_6547, 0x4965_6e69, 0x6c65_746e) // "GenuineIntel"
}

/// Energy-status-unit exponent (energy unit = 1/2^ESU joule), or `None` without RAPL.
fn esu() -> Option<u32> {
    match UNIT.load(Ordering::Relaxed) {
        0 => {
            let v = if is_intel() { rdmsr_safe(MSR_RAPL_POWER_UNIT).map(|u| ((u >> 8) & 0x1F) + 1) } else { None };
            UNIT.store(v.unwrap_or(u64::MAX), Ordering::Relaxed);
            v.map(|e| (e - 1) as u32)
        }
        u64::MAX => None,
        e => Some((e - 1) as u32),
    }
}

/// `msr` is on the allowlist and the CPU implements it. `cpu` is -1 (package scope, any CPU) or the
/// calling CPU's dense index: reads of another CPU are not supported (-EINVAL).
/// Returns the 64-bit value (counters here are < 2^63) or a negative errno.
pub fn rdmsr_allowed(cpu: i64, msr: u32) -> i64 {
    if !ALLOWED.contains(&msr) { return EPERM; }
    if cpu >= 0 && cpu as usize != unsafe { crate::smp::arch_cpu_id() } { return EINVAL; }
    if !is_intel() { return EIO; }
    match rdmsr_safe(msr) { Some(v) => (v & i64::MAX as u64) as i64, None => EIO }
}

/// Domain table: (name, energy MSR). Index 0 = package, 1 = core, 2 = uncore, 3 = psys.
const DOMAINS: [(&str, u32); 4] = [
    ("package-0", MSR_PKG_ENERGY), ("core", MSR_PP0_ENERGY), ("uncore", MSR_PP1_ENERGY), ("psys", MSR_PSYS_ENERGY),
];

/// Bitmask of present domains (bit i = `DOMAINS[i]`): the package one is the gate.
pub fn domains() -> u32 {
    if esu().is_none() || rdmsr_safe(MSR_PKG_ENERGY).is_none() { return 0; }
    let mut m = 1;
    for i in 1..DOMAINS.len() {
        if rdmsr_safe(DOMAINS[i].1).is_some_and(|v| i != 3 || v != 0) { m |= 1 << i; }
    }
    m
}

/// Energy of domain `i` in microjoules, wrapping at [`max_energy_range_uj`] like Linux.
pub fn energy_uj(i: usize) -> Option<u64> {
    let e = esu()?;
    let raw = rdmsr_safe(DOMAINS.get(i)?.1)? & 0xFFFF_FFFF;
    Some((raw * 1_000_000) >> e)
}

pub fn max_energy_range_uj() -> Option<u64> { Some(((1u64 << 32) * 1_000_000) >> esu()?) }

/// sysfs hook: bitmask of present domains.
#[no_mangle]
pub extern "C" fn arch_powercap_domains() -> u32 { domains() }

/// sysfs hook: energy of domain `i` in uJ (u64::MAX = unreadable).
#[no_mangle]
pub extern "C" fn arch_powercap_energy_uj(i: usize) -> u64 { energy_uj(i).unwrap_or(u64::MAX) }

/// sysfs hook: wrap range in uJ (0 = unavailable).
#[no_mangle]
pub extern "C" fn arch_powercap_max_range_uj() -> u64 { max_energy_range_uj().unwrap_or(0) }
