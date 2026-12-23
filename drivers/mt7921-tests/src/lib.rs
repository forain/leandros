//! Host tests for the MT7921 hardware-independent modules, included verbatim.
extern crate alloc;

#[path = "../../src/mt76/bus.rs"]
pub mod bus;

#[path = "../../src/mt76/fw.rs"]
pub mod fw;

#[path = "../../src/mt76/regs.rs"]
pub mod regs;

#[path = "../../src/mt76/dma.rs"]
pub mod dma;

#[path = "../../src/mt76/mcu.rs"]
pub mod mcu;

#[path = "../../src/mt76/sim.rs"]
pub mod sim;

#[path = "../../src/mt76/op.rs"]
pub mod op;

#[path = "../../src/mt76/sta.rs"]
pub mod sta;

#[path = "../../src/wifi_he.rs"]
pub mod wifi_he;

#[path = "../../src/wifi_crypto.rs"]
pub mod wifi_crypto;
#[path = "../../src/wifi_frame.rs"]
pub mod wifi_frame;
#[path = "../../src/wifi_ht.rs"]
pub mod wifi_ht;
#[path = "../../src/wifi_sae.rs"]
pub mod wifi_sae;
#[path = "../../src/iwl_sae.rs"]
pub mod iwl_sae;
#[path = "../../src/wifi_sta.rs"]
pub mod wifi_sta;

#[cfg(test)]
mod fw_tests;
#[cfg(test)]
mod sta_tests;
#[cfg(test)]
mod he_tests;
#[cfg(test)]
mod mcu_tests;
#[cfg(test)]
mod sim_tests;
#[cfg(test)]
mod dma_tests;
#[cfg(test)]
mod op_tests;
