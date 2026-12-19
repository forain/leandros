//! Stand-in for `drivers::i915` when the `i915` feature (CONFIG_I915) is off.
//! Same public / crate-visible API as `i915/mod.rs`: `run` does nothing, so no
//! GPU is probed and no DRM node is registered; the log and timing helpers
//! that `acpi_power` shares keep working.

use alloc::string::String;

/// Pure display-register maths: no hardware access, shared with the DRM ioctl
/// layer (modifier lists, FB2 plane-1 fields), so it exists with the driver off.
#[path = "i915/hw.rs"]
pub mod hw;

/// What the kernel knows about the boot framebuffer.
pub struct BootEnv {
    pub fb_phys: u64,
    pub fb_width: u32,
    pub fb_height: u32,
    pub fb_pitch: u32,
}

pub fn run(_env: &BootEnv) {}
pub fn kexec_quiesce() -> alloc::vec::Vec<String> { alloc::vec::Vec::new() }
pub fn pm_suspend() -> Result<String, String> { Ok(String::new()) }
pub fn pm_resume() -> Result<String, String> { Ok(String::new()) }
pub fn lastclose() {}
pub fn proc_text() -> Option<String> { crate::drm_class::proc_text() }
pub fn set_tmpfs_census(f: fn() -> Option<[u64; 9]>) { crate::drm_class::set_tmpfs_census(f) }
pub fn prime_dedup(obj: u32) -> bool { crate::drm_class::prime_dedup(obj) }
pub fn ptecheck_fd_to_handle(fd: i32, open_id: u32, obj: Option<u32>, handle: u32) { crate::drm_class::ptecheck_fd_to_handle(fd, open_id, obj, handle) }
pub fn ptecheck_dmabuf_mmap(obj: u32, off: u64, frames: &[usize]) { crate::drm_class::ptecheck_dmabuf_mmap(obj, off, frames) }

pub mod backlight {
    pub fn get() -> Option<(u32, u32)> { crate::power_sysfs::bl_get() }
    pub fn set(duty: u32) -> bool { crate::power_sysfs::bl_set(duty) }
}
