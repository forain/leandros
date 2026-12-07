//! Host tests for the MT7921 hardware-independent modules, included verbatim.
extern crate alloc;

#[path = "../../src/mt76/fw.rs"]
pub mod fw;

#[path = "../../src/mt76/mcu.rs"]
pub mod mcu;

#[cfg(test)]
mod fw_tests;
#[cfg(test)]
mod mcu_tests;
