//! `kmod` backend of the kernel-environment seam: the names nvidia-rm uses from `drivers`, `sched`
//! and `mm`, implemented over kmod-kapi / kmod-gpu (the module build, modules/nvidia). Same shapes as
//! the built-in kernel crates; the primitives the kapi has no direct equivalent for live in `prims`.
extern crate alloc;

mod prims;

pub mod drivers {
    use alloc::vec::Vec;
    pub use kmod_gpu::{cmdline_known, cmdline_opt, cmdline_word, DriverError};
    pub mod irq {
        pub use kmod_kapi::irq::*;
    }

    pub mod pci {
        pub use kmod_gpu::pci::*;
        pub use kmod_kapi::pci::cap;
        pub const CMD_IO: u16 = 1 << 0;
        /// Raw serial text (no newline added by the caller's text).
        pub fn serial_debug(s: &str) { kmod_gpu::emit(s) }
        pub fn find_function(vendor: u16, device: u16) -> Option<PciFunction> {
            scan().into_iter().find(|p| p.vendor_id == vendor && p.device_id == device).map(|p| p.function())
        }
    }

    pub mod firmware {
        use alloc::vec::Vec;
        #[derive(Debug)]
        pub enum FwError { NoRoot, Fs(i32), NoMemory, TooBig }
        /// A firmware image: the kernel keeps it mapped and contiguous until released.
        pub struct Firmware { h: usize, p: *const u8, n: usize, crc: u32 }
        unsafe impl Send for Firmware {}
        unsafe impl Sync for Firmware {}
        pub fn root_ready() -> bool { kmod_kapi::sys_common::fw_root_ready() }
        fn crc32_of(d: &[u8]) -> u32 {
            let mut c = !0u32;
            for &b in d { c ^= b as u32; for _ in 0..8 { c = (c >> 1) ^ (0xEDB8_8320 & (!(c & 1)).wrapping_add(1)); } }
            !c
        }
        pub fn request_firmware(path: &str, max_len: usize) -> Result<Firmware, FwError> {
            if !root_ready() { return Err(FwError::NoRoot); }
            let (h, p, n) = kmod_kapi::sys_common::fw_request(path, max_len).ok_or(FwError::Fs(-2))?;
            if n > max_len { kmod_kapi::sys_common::fw_release(h); return Err(FwError::TooBig); }
            let crc = crc32_of(unsafe { core::slice::from_raw_parts(p, n) });
            Ok(Firmware { h, p, n, crc })
        }
        impl Firmware {
            pub fn len(&self) -> usize { self.n }
            pub fn is_empty(&self) -> bool { self.n == 0 }
            pub fn crc32(&self) -> u32 { self.crc }
            pub fn compute_crc32(&self) -> u32 { crc32_of(unsafe { core::slice::from_raw_parts(self.p, self.n) }) }
            /// Kernel virtual address of the contiguous image.
            pub fn map(&mut self) -> Option<usize> { Some(self.p as usize) }
            pub fn read_at(&self, off: usize, buf: &mut [u8]) -> usize {
                let n = buf.len().min(self.n.saturating_sub(off));
                unsafe { core::ptr::copy_nonoverlapping(self.p.add(off), buf.as_mut_ptr(), n); }
                n
            }
        }
        impl Drop for Firmware { fn drop(&mut self) { kmod_kapi::sys_common::fw_release(self.h) } }
        #[allow(unused)] fn _v(_: Vec<u8>) {}
    }

    pub mod gpu_kms { pub use kmod_gpu::kms::*; pub fn active() -> bool { kmod_gpu::registered() } }
    pub mod gpu_uapi { pub use kmod_gpu::uapi::*; }

    pub mod framebuffer {
        pub fn hw_hold(on: bool) -> bool { kmod_kapi::nv::fb_hw_hold(on).is_ok() }
        pub fn hw_held() -> bool { kmod_kapi::nv::fb_hw_held() }
        pub fn drm_scanout_claim(id: u32) { let _ = kmod_kapi::nv::fb_scanout_claim(id); }
        pub fn drm_scanout_release(id: u32) { let _ = kmod_kapi::nv::fb_scanout_release(id); }
    }

    pub mod drm_offset {
        pub use kmod_gpu::drm::{offset_for, offset_release as release};
    }

    pub mod sync_file { pub fn pending_count() -> usize { kmod_kapi::nv::sync_file_pending() } }

    pub mod drm_device_interface {
        pub use kmod_gpu::drm::*;
        pub fn alloc_bo_obj() -> u32 { kmod_kapi::nv::alloc_bo_obj() }
        pub fn fence_wait_stats_take() -> (u64, u64, u64, u64, u64) {
            let s = kmod_kapi::nv::fence_wait_stats_take();
            (s[0], s[1], s[2], s[3], s[4])
        }
        #[derive(Default)]
        pub struct ExtFrameStats { pub events: u64, pub q2d_ns: u64, pub q2d_max_ns: u64, pub d2c_n: u64, pub d2c_ns: u64,
                                   pub d2c_max_ns: u64, pub d2c_idle: u64, pub gap_max_ns: u64, pub active_ns: u64, pub active_n: u64 }
        pub fn ext_frame_stats_take() -> ExtFrameStats {
            let v = kmod_kapi::nv::ext_frame_stats_take();
            let g = |i: usize| v.get(i).copied().unwrap_or(0);
            ExtFrameStats { events: g(0), q2d_ns: g(1), q2d_max_ns: g(2), d2c_n: g(3), d2c_ns: g(4), d2c_max_ns: g(5),
                            d2c_idle: g(6), gap_max_ns: g(7), active_ns: g(8), active_n: g(9) }
        }

        /// `*BACKEND_MMAP_PIN.lock() = Some(f)` installs the backend page-pin hook (module build: through the
        /// DRM ops table's `mmap_pin`).
        pub struct MmapPinSlot;
        pub struct PinGuard(Option<fn(usize, usize, u32) -> Option<alloc::vec::Vec<usize>>>);
        impl MmapPinSlot { pub fn lock(&self) -> PinGuard { PinGuard(None) } }
        impl core::ops::Deref for PinGuard { type Target = Option<fn(usize, usize, u32) -> Option<alloc::vec::Vec<usize>>>; fn deref(&self) -> &Self::Target { &self.0 } }
        impl core::ops::DerefMut for PinGuard { fn deref_mut(&mut self) -> &mut Self::Target { &mut self.0 } }
        impl Drop for PinGuard { fn drop(&mut self) { if let Some(f) = self.0 { kmod_gpu::uapi::set_mmap_pin(f); } } }
        pub static BACKEND_MMAP_PIN: MmapPinSlot = MmapPinSlot;
    }

    pub mod gpu_hooks {
        pub struct KexecOut { pub lines: alloc::vec::Vec<alloc::string::String>, pub force_reset: Option<(u8, u8, u8)> }
        pub fn register_late_start(f: fn()) { super::super::prims::late_start(f) }
        pub fn register_kexec_unload(f: fn() -> KexecOut) { super::super::prims::kexec_unload(f) }
        /// Hand both hooks to the kernel. Done after `init` has queued its work: a hook registered on a running
        /// system runs at once.
        pub fn arm() { super::super::prims::arm_hooks() }
    }
    #[allow(unused)]
    fn _v(_: Vec<u8>) {}
}

pub mod mm {
    pub use kmod_kapi::mm::{phys_to_virt, pageref};
    pub fn virt_to_phys(v: usize) -> usize { kmod_kapi::mm::virt_to_phys(v) }
    pub mod kva {
        pub use kmod_kapi::mm::kva::{ioremap, CacheMode};
        fn code(m: CacheMode) -> u32 { match m { CacheMode::Uncached => 0, CacheMode::WriteCombining => 1, CacheMode::WriteBack => 2 } }
        pub fn iounmap(va: usize) -> bool { kmod_kapi::sys_common::iounmap(va, 0); true }
        pub fn vmap(pages: &[u64], mode: CacheMode) -> Option<usize> { kmod_kapi::plat::vmap(pages, code(mode)) }
        pub fn vunmap(va: usize) -> bool { unsafe { kmod_abi::plat::sys_plat::kapi_vunmap(va) }; true }
        /// The kernel gates the actual free (kapi_page_free_pinned); nothing to park on this side.
        pub fn free_frames(phys: usize, order: usize, f: fn(usize, usize)) { f(phys, order) }
        pub fn in_window(va: usize) -> bool { kmod_kapi::nv::kva_in_window(va) }
        pub fn stats() -> (usize, usize, usize) { let s = kmod_kapi::nv::kva_stats(); (s[0] as usize, s[1] as usize, s[2] as usize) }
    }
    pub mod buddy {
        pub use kmod_kapi::mm::buddy::{alloc, alloc_below, free, free_pages, total_pages};
        pub const MAX_ORDER: usize = 11;
        pub fn phys_end() -> usize { kmod_kapi::nv::phys_end() as usize }
    }
    pub mod atomic_pool {
        pub fn alloc(size: usize, align: usize) -> *mut u8 { kmod_kapi::nv::atomic_alloc(size, align) }
        pub fn free(p: *mut u8) -> bool { kmod_kapi::nv::atomic_free(p) }
    }
}

pub mod sched {
    pub use super::prims::{deadline_after, hrtimer, kthread, monotonic_ns, workqueue};
    pub use kmod_kapi::sched::random;
    pub use kmod_kapi::nv::{active_cpu_count, current_euid, current_tgid, realtime_ns};
    pub use kmod_kapi::nv::nvrm_state;
    pub use kmod_gpu::sched::uaccess;

    pub fn current_pid() -> u32 { kmod_kapi::sys_common::current_pid() }
    /// The current CPU number (`kapi_cpu_id`, the completion-handler export).
    pub unsafe fn cpu_id() -> usize { kmod_kapi::blk::env::ipi::cpu_id() }
    pub fn yield_now(_why: &str) { kthread::yield_now() }
    /// Path of the calling process's executable (the kapi has no per-tgid query).
    pub fn exe_path(_tgid: u32, out: &mut [u8]) -> Option<usize> {
        let p = kmod_kapi::nv::exe_path()?;
        let n = p.len().min(out.len());
        out[..n].copy_from_slice(&p.as_bytes()[..n]);
        Some(n)
    }

    pub mod ksync {
        pub use super::super::prims::{deadline_after, KCompletion, KRawMutex, KRawRwLock, KSemaphore, RawSpinLock};
        pub use kmod_kapi::nv::LazyMutex as KMutex;
    }
    pub mod irqctx {
        pub use kmod_kapi::nv::{atomic_depth, can_sleep, in_irq};
        pub fn sleep_forbidden_reason() -> Option<&'static str> { super::super::prims::intern(kmod_kapi::nv::sleep_forbidden_reason()?) }
    }
    pub mod caps {
        pub const CAP_SYS_ADMIN: u32 = 21;
        pub fn host_capable(cap: u32) -> bool { kmod_kapi::nv::host_capable(cap) }
    }
}

// ---- the two C symbols the built-in kernel defines and this crate references by name ----
/// Kernel console print (UART + klog + VT): the module goes through `kapi_log`, line-buffered.
#[no_mangle]
pub unsafe extern "C" fn serial_print_str_raw(s: *const u8, len: usize) {
    if s.is_null() { return; }
    kmod_gpu::emit(&alloc::string::String::from_utf8_lossy(core::slice::from_raw_parts(s, len)));
}
/// The TSC rate (`kapi_tsc_khz`): `os_get_cpu_frequency` and the time conversions read it by this name.
#[no_mangle]
pub extern "C" fn arch_tsc_khz() -> u64 { kmod_kapi::nv::tsc_khz() }
