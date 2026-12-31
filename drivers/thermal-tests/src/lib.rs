//! Host tests of the temperature logic, included verbatim from the kernel source: the tests are in those files, and most
//! of them are behind features of the `drivers` crate.
#![cfg(test)]
#![allow(dead_code)]
extern crate alloc;

#[path = "../../src/hwmon/coretemp_logic.rs"]
mod coretemp_logic;
#[path = "../../src/thermal/acpi.rs"]
mod acpi;
#[path = "../../src/thermal_records.rs"]
mod records;
#[path = "../../src/thermal_core/policy.rs"]
mod policy;
#[path = "../../src/thermal_core/text.rs"]
mod text;
#[path = "../../src/thermal/sim.rs"]
mod sim;

/// What thermal_sim calls in the kernel; its test only needs the clock's arithmetic.
mod kenv {
    pub fn cmdline() -> &'static str { "" }
    pub fn serial_raw(_: &str) {}
    pub mod sched { pub fn monotonic_ns() -> u64 { 0 } }
    pub mod thermal {
        use kmod_abi::thermal::{KHwmonOps, KTzOps};
        pub fn zone_register(_: &KTzOps) -> i32 { -19 }
        pub fn zone_unregister(_: u32) {}
        pub fn hwmon_register(_: &KHwmonOps) -> i32 { -19 }
        pub fn hwmon_unregister(_: u32) {}
    }
}
