//! Host tests for the MT7921 hardware-independent modules, included verbatim.
extern crate alloc;

#[path = "../../src/mt76/bus.rs"]
pub mod bus;

#[path = "../../src/mt76/fw.rs"]
pub mod fw;

#[path = "../../src/mt76/mcu.rs"]
pub mod mcu;

#[path = "../../src/mt76/sim.rs"]
pub mod sim;

#[cfg(test)]
mod fw_tests;
#[cfg(test)]
mod mcu_tests;
#[cfg(test)]
mod sim_tests;
