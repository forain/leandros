//! The kernel-owned instance of the shared virtio-gpu atomics (modsplit-vg VG2); never part of a module.
pub static SHARED: crate::vgpu_abi::VgShared = crate::vgpu_abi::VgShared::new();
