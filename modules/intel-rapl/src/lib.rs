//! Intel RAPL powercap provider as a loadable module (`CONFIG_INTEL_RAPL=m`): the SAME provider source as the built-in form
//! (`provider.rs`) over kmod-kapi. Autoloaded by the platform announcement `leandros,intel-rapl` (Intel CPU, or `rapl.sim=1`
//! for tests); `kmodctl unload intel_rapl` withdraws the sysfs tree, `load` brings it back. All MSR access is the kernel's
//! allowlist (`kapi_rdmsr_allowed` / `kapi_wrmsr_allowed`: writes only the RAPL power limits).
#![no_std]

extern crate alloc;

mod detect;
mod provider;

mod env {
    use alloc::string::String;
    pub fn rdmsr(cpu: i32, msr: u32) -> Result<u64, i64> { kmod_kapi::msr::read(cpu, msr) }
    pub fn wrmsr(cpu: i32, msr: u32, v: u64) -> Result<(), i64> { kmod_kapi::msr::write(cpu, msr, v) }
    pub fn register(ops: &kmod_abi::powercap::KPowercapOps) -> i32 { kmod_kapi::powercap::register(ops) }
    pub fn unregister() { kmod_kapi::powercap::unregister(); }
    pub fn cmdline() -> &'static str { kmod_kapi::cmdline() }
    pub fn log(s: &str) { let s: String = alloc::format!("{}", s); kmod_rt::kinfo!("{}", s); }
}

kmod_rt::module! { name: "intel_rapl", init: init, exit: exit, of: ["leandros,intel-rapl"] }

fn init() -> i32 { provider::init() }
fn exit() { provider::exit() }
