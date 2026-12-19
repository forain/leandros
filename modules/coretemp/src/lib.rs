//! coretemp as a loadable module: the SAME driver source as the built-in (`drivers/src/hwmon/coretemp.rs`)
//! with `kenv` over the kmod-kapi shim. Autoloads on `leandros,x86-coretemp`, which the kernel announces
//! on Intel CPUs with CPUID.06H:EAX[0]. Init returns -19 where the CPU has no digital sensor (TCG, most
//! hypervisors), registering nothing.
#![no_std]

mod kenv {
    pub use kmod_kapi::{mm, pci, sched};
    pub mod coretemp {
        use kmod_abi::thermal::{KHwmonOps, KTzOps};
        pub fn zone_register(o: &KTzOps) -> i32 { kmod_kapi::thermal::zone_register(o) }
        pub fn zone_unregister(id: u32) -> i32 { kmod_kapi::thermal::zone_unregister(id) }
        pub fn hwmon_register(o: &KHwmonOps) -> i32 { kmod_kapi::thermal::hwmon_register(o) }
        pub fn hwmon_unregister(id: u32) -> i32 { kmod_kapi::thermal::hwmon_unregister(id) }
        pub fn rdmsr_on(cpu: u32, msr: u32) -> i64 { kmod_kapi::thermal::rdmsr_allowed(cpu, msr) }
        pub fn cpu_topo(cpu: u32) -> i64 { kmod_kapi::thermal::cpu_topo(cpu) }
        pub fn cpu_count() -> u32 { kmod_kapi::nv::active_cpu_count() }
        pub fn log(s: &str) { kmod_rt::kinfo!("{}", s); }
    }
}

// `coretemp.rs` names its pure decode as `super::coretemp_logic` (the crate root here, `hwmon` in the kernel).
#[path = "../../../drivers/src/hwmon/coretemp_logic.rs"]
mod coretemp_logic;
#[path = "../../../drivers/src/hwmon/coretemp.rs"]
mod coretemp;

kmod_rt::module! {
    name: "coretemp",
    init: init,
    exit: exit,
    of: ["leandros,x86-coretemp"]
}

fn init() -> i32 { coretemp::init() }
fn exit() { coretemp::shutdown(); }
