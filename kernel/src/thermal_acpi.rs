//! Built-in form of the ACPI thermal zone provider (CONFIG_ACPI_THERMAL=y): the module's own provider source
//! (`modules/acpi-thermal/src/provider.rs`) over direct calls into the kapi exports (owner 0 = the kernel).
//! `=m` builds `modules/acpi-thermal` instead (feature `mod-acpi-thermal`), which the platform announcement
//! `leandros,acpi-thermal` autoloads once the namespace has a ThermalZone.
#[cfg(feature = "drv-acpi-thermal")]
use drivers::thermal::acpi as decode;

#[cfg(feature = "drv-acpi-thermal")]
mod env {
    use alloc::format;
    use kmod_abi::thermal::KTzOps;
    use kmod_abi::KmodId;
    use crate::kmod::exports as x;
    pub const KIND_THERMAL: u32 = x::ACPI_KIND_THERMAL;
    pub fn find_kind(kind: u32, idx: u32) -> i64 { x::kapi_acpi_find_kind(kind, idx) }
    pub fn path(h: i64, buf: &mut [u8]) -> isize { x::kapi_acpi_path(h, buf.as_mut_ptr(), buf.len()) }
    pub fn eval_int(h: i64, n: &[u8; 4]) -> Result<u64, i32> {
        let mut v = 0u64;
        match x::kapi_acpi_eval_int(h, n.as_ptr(), &mut v) { 0 => Ok(v), e => Err(e) }
    }
    pub fn notify_register(h: i64, cb: extern "C" fn(usize, u32), ctx: usize) -> i64 { x::kapi_acpi_notify_register(KmodId(0), h, cb, ctx) }
    #[allow(dead_code)] // unload: only the =m build has one
    pub fn notify_unregister(id: i64) { x::kapi_acpi_notify_unregister(KmodId(0), id); }
    pub fn zone_register(ops: &KTzOps) -> i32 {
        x::kapi_thermal_zone_register(KmodId(0), ops as *const _ as *const u8, core::mem::size_of::<KTzOps>())
    }
    #[allow(dead_code)] // unload: only the =m build has one
    pub fn zone_unregister(id: u32) { x::kapi_thermal_zone_unregister(KmodId(0), id); }
    pub fn update(id: u32) { x::kapi_thermal_update(id) }
    pub fn trips_changed(id: u32) { x::kapi_thermal_trips_changed(id) }
    pub fn log(s: &str) { crate::serial_print_str(&format!("{}\n", s)); }
}

#[cfg(feature = "drv-acpi-thermal")]
#[path = "../../modules/acpi-thermal/src/provider.rs"]
mod provider;

/// Register the zones (after `lappower::init` loaded the namespace). Returns the provider's status (logged by the caller).
#[cfg(feature = "drv-acpi-thermal")]
pub fn init() -> i32 { provider::init() }

/// True when the loaded namespace has at least one ThermalZone (the `leandros,acpi-thermal` announcement condition).
#[cfg(feature = "mod-acpi-thermal")]
pub fn has_zone() -> bool { drivers::acpi_power::with_ns(|ns, _| ns.nth_thermal(0).is_some()).unwrap_or(false) }
