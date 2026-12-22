//! intel_pch_thermal as a loadable module: the SAME driver source as the built-in
//! (`drivers/src/thermal/pch.rs` + `pch_hw.rs`), with `kenv` pointing at the kmod-kapi shim.
//! Autoloads by PCI alias for every id of the Linux intel_pch_thermal table. `init` returns -19 when no
//! such device exists (QEMU) or the sensor is locked off, and when no thermal core is loaded.
#![no_std]

extern crate alloc;

mod kenv {
    pub use kmod_kapi::{mm, pci, serial_raw, thermal};
}

#[path = "../../../drivers/src/thermal/pch_hw.rs"]
#[allow(dead_code)] // shared source: the kernel build checks it
mod pch_hw;
#[path = "../../../drivers/src/thermal/pch.rs"]
mod pch;

const _: () = assert!(pch_hw::DEVICES.len() == 9);

kmod_rt::module! {
    name: "intel_pch_thermal",
    init: init,
    exit: exit,
    ids: [
        kmod_rt::pci(0x8086, 0x9ca4),
        kmod_rt::pci(0x8086, 0x9d31),
        kmod_rt::pci(0x8086, 0xa131),
        kmod_rt::pci(0x8086, 0x9df9),
        kmod_rt::pci(0x8086, 0xa379),
        kmod_rt::pci(0x8086, 0x02f9),
        kmod_rt::pci(0x8086, 0x06f9),
        kmod_rt::pci(0x8086, 0xa1b1),
        kmod_rt::pci(0x8086, 0x8d24)
    ]
}

extern "C" fn pm_resume(_: usize, _buf: *mut u8, _cap: usize) -> i32 { pch::resume(); 0 }

fn init() -> i32 {
    let r = pch::init();
    if r != 0 { return r; }
    let ops = kmod_kapi::pm::KPmOps {
        size: core::mem::size_of::<kmod_kapi::pm::KPmOps>() as u32, phase: kmod_kapi::pm::pm_phase::PCI,
        suspend: None, resume: Some(pm_resume), freeze: None, thaw: None, shutdown: None,
        kexec_quiesce: None, resume_check: None, unload_quiesce: None,
    };
    let _ = kmod_kapi::pm::register2(&ops, 0);
    0
}

fn exit() { pch::exit(); }
