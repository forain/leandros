//! kapi exports: thermal zones and hwmon chips (lane thermcore, orch/designs/lapthermal.md).
//! The kernel only forwards: the thermal core (`drivers::thermal_core`, built in or the `thermal` module)
//! owns numbering and policy behind `drivers::thermal_shim`. A provider's registrations are recorded
//! against its owner (`RegKind::THERMAL`) and withdrawn on unload or failed init.
use super::*;
use drivers::thermal_shim as shim;
use kmod_abi::thermal::{KHwmonOps, KThermalClassOps, KTzOps};

const CHIP_BIT: u64 = 1 << 32;

/// The provider's module generation: the running one, as the registry records it, not just the claimed one.
fn gen_of(claimed: KmodId) -> u32 { crate::kmod::gate::owner(claimed).0 as u32 }

/// The thermal core module hands over its `KThermalClassOps` (permanent: no `exit`). -22 short table, -17 taken.
#[no_mangle]
pub extern "C" fn kapi_thermal_class_register(owner: KmodId, ops: *const u8, size: usize) -> i32 {
    if ops.is_null() || size < core::mem::size_of::<KThermalClassOps>() { return -22; }
    let r = shim::class_register(crate::kmod::gate::owner(owner).0, unsafe { &*(ops as *const KThermalClassOps) });
    if r == 0 { crate::kmod::registry::note_registration(owner, RegKind::THERMAL_CLASS, 0); }
    r
}

/// Register a zone; returns its id or -errno (-19 until the core is up, -22 short table).
#[no_mangle]
pub extern "C" fn kapi_thermal_zone_register(owner: KmodId, ops: *const u8, size: usize) -> i32 {
    if ops.is_null() || size < core::mem::size_of::<KTzOps>() { return -22; }
    let r = shim::zone_register(gen_of(owner), unsafe { &*(ops as *const KTzOps) });
    if r >= 0 { crate::kmod::registry::note_registration(owner, RegKind::THERMAL, r as u64); }
    r
}

#[no_mangle]
pub extern "C" fn kapi_thermal_zone_unregister(owner: KmodId, id: u32) -> i32 {
    let r = shim::zone_unregister(gen_of(owner), id);
    if r == 0 { crate::kmod::registry::drop_registration(owner, RegKind::THERMAL, id as u64); }
    r
}

#[no_mangle]
pub extern "C" fn kapi_hwmon_register(owner: KmodId, ops: *const u8, size: usize) -> i32 {
    if ops.is_null() || size < core::mem::size_of::<KHwmonOps>() { return -22; }
    let r = shim::hwmon_register(gen_of(owner), unsafe { &*(ops as *const KHwmonOps) });
    if r >= 0 { crate::kmod::registry::note_registration(owner, RegKind::THERMAL, CHIP_BIT | r as u64); }
    r
}

#[no_mangle]
pub extern "C" fn kapi_hwmon_unregister(owner: KmodId, id: u32) -> i32 {
    let r = shim::hwmon_unregister(gen_of(owner), id);
    if r == 0 { crate::kmod::registry::drop_registration(owner, RegKind::THERMAL, CHIP_BIT | id as u64); }
    r
}

#[no_mangle]
pub extern "C" fn kapi_thermal_update(id: u32) { shim::update(id) }
/// Critical temperature in a zone: log, SIGUSR2 to init, kernel power-off after `thermal.emergency_ms`.
#[no_mangle]
pub extern "C" fn kapi_hw_protection_poweroff(reason: *const u8, len: usize) {
    let s = if reason.is_null() { "" } else { core::str::from_utf8(unsafe { core::slice::from_raw_parts(reason, len.min(200)) }).unwrap_or("thermal") };
    crate::power::hw_protection_poweroff(s);
}
#[no_mangle]
pub extern "C" fn kapi_thermal_trips_changed(id: u32) { shim::trips_changed(id) }

/// Unload / failed-init release of one provider registration (`RegKind::THERMAL`, handle = id or 1<<32 | id). By id AND owner:
/// the core uses ids again, so an old record may name what is another provider's now. The core knows the object by the owner
/// that `gen_of` gave at the registration, the one the record is kept under.
pub fn thermal_release(owner: KmodId, handle: u64) -> bool {
    let (gen, id) = (owner.0 as u32, handle as u32);
    let r = if handle & CHIP_BIT != 0 { shim::hwmon_unregister(gen, id) } else { shim::zone_unregister(gen, id) };
    r == 0 || r == -2 // -ENOENT: already gone, or not this owner's
}
