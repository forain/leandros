//! Host tests of the temperature logic, included verbatim from the kernel source: the tests are in those files, and the
//! `drivers` crate itself has no host build that could run them.
#![cfg(test)]
#![allow(dead_code)]
extern crate alloc;

#[path = "../../src/hwmon/coretemp_logic.rs"]
mod coretemp_logic;
#[path = "../../src/thermal/acpi.rs"]
mod acpi;
#[path = "../../src/thermal_core/policy.rs"]
mod policy;
#[path = "../../src/thermal_core/text.rs"]
mod text;
