//! NVIDIA (OpenRM) as a loadable module: the SAME driver crate as the built-in (`drivers/nvidia`,
//! feature `kmod` instead of `builtin`), with its kernel seam (`crate::kenv`) over kmod-kapi /
//! kmod-gpu, plus NVIDIA's libnvrm.a linked in by kmod-build.sh (modules/nvidia/link-extra).
//!
//! This lane only builds the module. `init` is a placeholder (-19: no device claimed); the load and
//! unload behaviour, the PCI alias and the Kconfig tristate come with the nvkmod lane.
#![no_std]

extern crate alloc;

kmod_rt::module! {
    name: "nvidia",
    init: init
}

fn init() -> i32 {
    // Keep the driver crate (and with it every `os*`/`nv*` callback libnvrm.a needs) in the link.
    core::hint::black_box(nvidia_rm::init as fn(&nvidia_rm::BootEnv));
    -19
}
