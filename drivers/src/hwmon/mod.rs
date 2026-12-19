//! hwmon-class sensor providers (lane coretemp, orch/designs/lapthermal.md section 3).
//! Each provider is one source file shared by the built-in driver and its loadable module.
pub mod coretemp_logic;
#[cfg(feature = "drv-coretemp")]
pub mod coretemp;
pub mod k10temp_hw;
#[cfg(feature = "k10temp")]
pub mod k10temp;
