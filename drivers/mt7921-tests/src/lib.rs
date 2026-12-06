//! Host tests for the MT7921 hardware-independent modules, included verbatim.
extern crate alloc;

#[path = "../../src/mt76/fw.rs"]
pub mod fw;

#[cfg(test)]
mod fw_tests;
