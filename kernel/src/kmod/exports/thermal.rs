//! kapi exports: thermal zones and hwmon chips (lane thermcore, orch/designs/lapthermal.md).
//! The kernel only forwards: the thermal core (`drivers::thermal_core`, built in or the `thermal` module)
//! owns numbering and policy behind `drivers::thermal_shim`.
use super::*;

/// The thermal core module hands over its `KThermalClassOps` (permanent: no `exit`). -22 short table, -17 taken.
#[no_mangle]
pub extern "C" fn kapi_thermal_class_register(_owner: KmodId, _ops: *const u8, _size: usize) -> i32 { -19 }

/// Register a zone; returns its id or -errno (-19 until the core is up).
#[no_mangle]
pub extern "C" fn kapi_thermal_zone_register(_owner: KmodId, _ops: *const u8, _size: usize) -> i32 { -19 }
#[no_mangle]
pub extern "C" fn kapi_thermal_zone_unregister(_owner: KmodId, _id: u32) -> i32 { -19 }
#[no_mangle]
pub extern "C" fn kapi_hwmon_register(_owner: KmodId, _ops: *const u8, _size: usize) -> i32 { -19 }
#[no_mangle]
pub extern "C" fn kapi_hwmon_unregister(_owner: KmodId, _id: u32) -> i32 { -19 }
#[no_mangle]
pub extern "C" fn kapi_thermal_update(_id: u32) {}
#[no_mangle]
pub extern "C" fn kapi_thermal_trips_changed(_id: u32) {}

/// Unload / failed-init release of one provider registration (`RegKind::THERMAL`, handle = id or 1<<32 | id).
pub fn thermal_release(_handle: u64) -> bool { true }
