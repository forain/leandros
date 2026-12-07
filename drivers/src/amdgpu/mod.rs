//! AMD GPU (Raphael iGPU, GC 10.3.6) support. Step 1 is the fake backend: `amdgpu.fake=1`
//! registers a render node that speaks the Linux amdgpu UAPI (`include/uapi/drm/amdgpu_drm.h`,
//! Linux 6.12+) with the values captured from the real GPU (`table`), so Mesa's radeonsi/RADV
//! and libdrm_amdgpu initialise and submit in QEMU before any bare-metal window. This follows
//! the `i915.fake` precedent (`i915/uapi.rs`, `Mode::Fake`). There is no hardware driver here
//! yet (phases A1..A5 of the design); `amdgpu.fake=1` is the only way the node appears.
//!
//!   `amdgpu.fake=1`       register the fake UAPI node (testing, QEMU)
//!   `amdgpu.uapi_log=N`   0 silent, 1 (default) errors and lifecycle, 2 every ioctl (klog only),
//!                         3 every ioctl on the console too

pub mod abi;
pub mod softcp;
pub mod table;
mod uapi;

pub(crate) use crate::kenv::{emit, emit_logonly};

pub(crate) fn log(msg: &str) {
    emit("[amdgpu] ");
    emit(msg);
    emit("\n");
}

pub(crate) fn dump(msg: &str) {
    emit_logonly("[amdgpu] ");
    emit_logonly(msg);
    emit_logonly("\n");
}

pub(crate) fn opt(key: &str) -> Option<u64> { crate::kenv::cmdline_opt(key) }

/// Called once from kernel init, after `i915::run`.
pub fn run() {
    if opt("amdgpu.fake") == Some(1) {
        if crate::kenv::uapi::active() {
            log("amdgpu.fake=1: another GPU UAPI backend is already registered; not registering");
            return;
        }
        uapi::register_fake();
    }
}
