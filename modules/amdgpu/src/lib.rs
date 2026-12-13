//! AMD GPU (the fake amdgpu UAPI backend, `amdgpu.fake=1`) as a loadable module: the SAME driver
//! source as the built-in (`drivers/src/amdgpu/mod.rs`), with the kernel seam (`kenv`) pointing at the
//! kmod-kapi shim (`lib/kmod-gpu`). The gpu_uapi table the driver registers is handed to the kernel
//! as an `extern "C"` `KDrmOps` table (`kapi_drm_register`), which cannot be unregistered, so the
//! module is PERMANENT once registered: `init` returns -19 (no `amdgpu.fake=1`, or another GPU uapi
//! backend already owns the node) before the first registration, and 0 after. The PCI alias
//! `1002:* class 030000` is for the future hardware driver and does not match anything in QEMU.
#![no_std]

extern crate alloc;

pub mod kenv;
pub use kenv::DriverError;

#[path = "../../../drivers/src/amdgpu/mod.rs"]
#[allow(dead_code, unused_imports, unused_variables, unused_mut, unused_macros)]
pub mod amdgpu;

kmod_rt::module! {
    name: "amdgpu",
    init: init,
    ids: [ kmod_rt::pci_vendor_class(0x1002, 0x030000, 0xff0000) ]
}

fn init() -> i32 {
    amdgpu::run();
    if !kenv::registered() { return -19; }
    0
}
