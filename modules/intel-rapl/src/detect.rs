//! Does this machine have RAPL (an Intel CPU, or `rapl.sim=1`)? Used by the provider, and by a `=m` kernel to announce the module.
pub fn is_intel() -> bool {
    #[cfg(target_arch = "x86_64")]
    { let r = core::arch::x86_64::__cpuid_count(0, 0); (r.ebx, r.edx, r.ecx) == (0x756e_6547, 0x4965_6e69, 0x6c65_746e) } // "GenuineIntel"
    #[cfg(not(target_arch = "x86_64"))]
    { false }
}

pub fn sim_requested(cmdline: &str) -> bool { cmdline.split_ascii_whitespace().any(|t| t == "rapl.sim=1") }
