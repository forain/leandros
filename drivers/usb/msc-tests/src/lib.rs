//! Host-side harness for the USB mass-storage module. Run with
//! `cargo test --manifest-path drivers/usb/msc-tests/Cargo.toml`.

// The one `UsbErr`/`BulkTransport` definition, shared with the xHCI driver.
#[path = "../../src/transport.rs"]
pub mod transport;

// Clock and log hooks (`usb_log!`, `now_ns`), used by the SCSI error ladder.
#[path = "../../src/platform.rs"]
#[macro_use]
pub mod platform;

#[path = "../../src/msc/mod.rs"]
pub mod msc;

#[path = "../../src/hubproto.rs"]
pub mod hubproto;

extern crate alloc;

#[path = "../../src/cfgdesc.rs"]
pub mod cfgdesc;

#[path = "../../src/binding.rs"]
pub mod binding;

#[cfg(test)]
mod tests;
#[cfg(test)]
mod cfgdesc_tests;
#[cfg(test)]
mod binding_tests;
#[cfg(test)]
mod hubproto_tests;
