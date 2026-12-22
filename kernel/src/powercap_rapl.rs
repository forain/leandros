//! Built-in form of the Intel RAPL powercap provider (CONFIG_INTEL_RAPL=y): the module's own provider source
//! (`modules/intel-rapl/src/provider.rs`) over direct calls into the kapi exports (owner 0 = the kernel).
//! `=m` builds `modules/intel-rapl` instead (feature `mod-intel-rapl`), autoloaded by `leandros,intel-rapl`.
#[cfg(feature = "drv-intel-rapl")]
mod env {
    use alloc::format;
    use kmod_abi::KmodId;
    use crate::kmod::exports as x;
    pub fn rdmsr(cpu: i32, msr: u32) -> Result<u64, i64> {
        let mut v = 0u64;
        match x::kapi_rdmsr_allowed(cpu, msr, &mut v) { 0 => Ok(v), e => Err(e) }
    }
    pub fn wrmsr(cpu: i32, msr: u32, v: u64) -> Result<(), i64> { match x::kapi_wrmsr_allowed(cpu, msr, v) { 0 => Ok(()), e => Err(e) } }
    pub fn register(ops: &kmod_abi::powercap::KPowercapOps) -> i32 {
        x::kapi_powercap_register(KmodId(0), ops as *const _ as *const u8, core::mem::size_of::<kmod_abi::powercap::KPowercapOps>())
    }
    #[allow(dead_code)] // unload: only the =m build has one
    pub fn unregister() { x::kapi_powercap_unregister(KmodId(0)); }
    pub fn cmdline() -> &'static str { crate::boot_cmdline().unwrap_or("") }
    pub fn log(s: &str) { crate::serial_print_str(&format!("[powercap] {}\n", s)); }
}

#[path = "../../modules/intel-rapl/src/detect.rs"]
mod detect;
#[cfg(feature = "drv-intel-rapl")]
#[path = "../../modules/intel-rapl/src/provider.rs"]
mod provider;

/// `=y`: register the RAPL domains the CPU has (QEMU TCG and most VMs have none: -ENODEV, logged by the caller).
#[cfg(feature = "drv-intel-rapl")]
pub fn init() -> i32 { provider::init() }

/// `=m`: the `leandros,intel-rapl` announcement condition.
#[cfg(feature = "mod-intel-rapl")]
pub fn wanted() -> bool { detect::sim_requested(crate::boot_cmdline().unwrap_or("")) || detect::is_intel() }
