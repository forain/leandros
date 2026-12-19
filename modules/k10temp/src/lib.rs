//! AMD Zen k10temp hwmon provider as a loadable module: the SAME driver source as the built-in
//! (`drivers/src/hwmon/k10temp.rs`), with `kenv` over the kmod-kapi shim. Autoloads by PCI alias 1022:14e3
//! (Raphael DF function 3). With no such device, or an unreadable SMN, `init` returns -19 before it registers
//! anything, so the module unloads cleanly (QEMU, Intel).
#![no_std]

extern crate alloc;

mod kenv {
    pub use kmod_kapi::{pci, serial_raw};
    /// Read-only AMD SMN register read through the kernel export.
    pub fn smn_read(node: u32, addr: u32) -> Option<u32> { kmod_kapi::smn::read(node, addr) }
    pub mod thermal {
        pub use kmod_kapi::thermal::{hwmon_register, hwmon_unregister};
    }
}

#[path = "../../../drivers/src/hwmon/k10temp_hw.rs"]
mod k10temp_hw;
#[path = "../../../drivers/src/hwmon/k10temp.rs"]
mod k10temp;

kmod_rt::module! {
    name: "k10temp",
    init: init,
    exit: exit,
    ids: [kmod_rt::pci(0x1022, 0x14e3)]
}

fn init() -> i32 { k10temp::init() }

fn exit() { k10temp::exit(); }
