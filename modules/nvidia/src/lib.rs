//! NVIDIA (OpenRM) as a loadable module: the SAME driver crate as the built-in (`drivers/nvidia`,
//! feature `kmod` instead of `builtin`), with its kernel seam (`crate::kenv`) over kmod-kapi /
//! kmod-gpu, plus NVIDIA's libnvrm.a linked in by kmod-build.sh (modules/nvidia/link-extra).
//!
//! Loads by the PCI alias vendor 10de + class 03xxxx (VGA and 3D controllers). `init` answers ENODEV (-19)
//! when no NVIDIA display function is present (and no `nvrm.testdev` function or `nvrm.selftest=abi`
//! asks for the RM without a GPU). The module is unloadable until a GPU registers DRM/KMS: then the
//! registry answers EBUSY ("display in use"), as for i915. Without a GPU (the testdev path, the ABI
//! self-test, detection only) `exit` drops the work queue and the kernel releases the owner-tagged rest.
#![no_std]

extern crate alloc;

kmod_rt::module! {
    name: "nvidia",
    init: init,
    exit: exit,
    ids: [ kmod_rt::pci_vendor_class(0x10de, 0x030000, 0xff0000) ]
}

fn klog_flush() { kmod_kapi::nv::klog_flush() }

fn init() -> i32 {
    // Keep every `os*`/`nv*` callback libnvrm.a needs in the link: `module_init` references the whole crate.
    let (fb_phys, fb_width, fb_height, fb_pitch) = match kmod_kapi::gfx::boot_fb() {
        Some(f) => (f.phys, f.width, f.height, f.pitch),
        None => (0, 0, 0, 0),
    };
    let env = nvidia_rm::BootEnv {
        cmdline: kmod_kapi::cmdline(),
        fb_phys, fb_width, fb_height, fb_pitch,
        log_flush: klog_flush,
        rsdp_phys: kmod_kapi::nv::rsdp_phys(),
    };
    nvidia_rm::module_init(&env)
}

fn exit() {
    nvidia_rm::module_exit();
}
