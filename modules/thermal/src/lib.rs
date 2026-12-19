//! The thermal/hwmon core as a loadable module (CONFIG_THERMAL=m, lane thermcore): the SAME source as the
//! built-in (`drivers/src/thermal_core`) over a module-side `kenv`. It hands its `KThermalClassOps` table to
//! the kernel seam (`kapi_thermal_class_register`); providers (thermal_sim, coretemp, ...) then register
//! zones and chips through the kapi. Permanent: no `exit` (it owns the registry the sysfs server reads).
#![no_std]
extern crate alloc;

pub mod kenv {
    pub use kmod_kapi::{cmdline, sched, serial_raw, thermal};
}

#[path = "../../../drivers/src/thermal_core/mod.rs"]
pub mod thermal_core;

kmod_rt::module! { name: "thermal", init: init }

fn init() -> i32 { thermal_core::init() }
