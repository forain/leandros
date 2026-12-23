//! Host tests for the brcmf chip/protocol layer (lane pibrcmf-core).
extern crate alloc;

#[allow(dead_code)]
pub mod brcmf;
/// Shared 802.11 parsing the brcmf scan results are checked against (lane pibrcmf-net).
#[path = "../../src/wifi_frame.rs"]
pub mod wifi_frame;
/// The table a radio registers; `kenv` stands in for the kernel it registers with.
#[path = "../../src/wifi_radio.rs"]
#[allow(dead_code)] // shared source: the kernel build checks it
pub mod wifi_radio;
mod kenv {
    use crate::wifi_radio::{KLegacy, KWifiRadioOps};
    pub fn wifi_register(_: *const KWifiRadioOps, _: usize, _: *const KLegacy) -> i32 { -19 }
}
#[path = "../../src/wifi_crypto.rs"]
pub mod wifi_crypto;
#[path = "../../src/wifi_sae.rs"]
pub mod wifi_sae;
#[path = "../../src/iwl_sae.rs"]
pub mod iwl_sae;
#[path = "../../src/wifi_pref.rs"]
pub mod wifi_pref;
#[path = "../../src/wifi_wrongkey.rs"]
pub mod wifi_wrongkey;

#[cfg(test)]
mod mock;
#[cfg(test)]
mod tests;
#[cfg(test)]
mod net_tests;
