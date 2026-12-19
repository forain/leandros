//! ACPI thermal zones (`acpitz`) as a loadable module: the SAME provider source as the built-in form
//! (`provider.rs`), over kmod-kapi. Autoloaded by the platform announcement `leandros,acpi-thermal` (the kernel announces
//! it when the namespace has a ThermalZone). Needs the `thermal` core (-ENODEV without it).
#![no_std]

extern crate alloc;

#[path = "../../../drivers/src/thermal/acpi.rs"]
#[allow(dead_code)]
mod decode;
mod provider;

mod env {
    use alloc::string::String;
    use kmod_abi::thermal::{KTzOps};
    pub const KIND_THERMAL: u32 = kmod_kapi::acpi::KIND_THERMAL;
    pub fn find_kind(kind: u32, idx: u32) -> i64 { kmod_kapi::acpi::find_kind(kind, idx) }
    pub fn path(h: i64, buf: &mut [u8]) -> isize { kmod_kapi::acpi::path(h, buf) }
    pub fn eval_int(h: i64, n: &[u8; 4]) -> Result<u64, i32> { kmod_kapi::acpi::eval_int(h, n) }
    pub fn notify_register(h: i64, cb: extern "C" fn(usize, u32), ctx: usize) -> i64 { kmod_kapi::acpi::notify_register(h, cb, ctx) }
    pub fn notify_unregister(id: i64) { kmod_kapi::acpi::notify_unregister(id); }
    pub fn zone_register(ops: &KTzOps) -> i32 { kmod_kapi::thermal::zone_register(ops) }
    pub fn zone_unregister(id: u32) { kmod_kapi::thermal::zone_unregister(id); }
    pub fn update(id: u32) { kmod_kapi::thermal::update(id) }
    pub fn trips_changed(id: u32) { kmod_kapi::thermal::trips_changed(id) }
    pub fn log(s: &str) { let s: String = alloc::format!("{}", s); kmod_rt::kinfo!("{}", s); }
}

kmod_rt::module! { name: "acpi_thermal", init: init, exit: exit, of: ["leandros,acpi-thermal"] }

fn init() -> i32 { provider::init() }
fn exit() { provider::exit() }
