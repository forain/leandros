//! Module-side shims for the GPU-module kapi group (`kernel/src/kmod/exports/nvrm.rs`): work queues,
//! task info, IRQ-context queries, console/scanout hold, `/proc/nvrm_state`, boot/kexec hooks.
//! Unused until the NVIDIA module lane builds on it. Owner is always `crate::owner()`.
use crate::owner;
use alloc::string::String;
use alloc::vec::Vec;
use kmod_abi::sys;

/// A work queue owned by this module. `destroy` (or the kernel, on a failed init / unload) stops it.
#[derive(Clone, Copy)]
pub struct WorkQueue(usize);
impl WorkQueue {
    /// Task context. None when the kernel could not start the worker.
    pub fn new(name: &str) -> Option<WorkQueue> {
        match unsafe { sys::kapi_wq_create(owner(), name.as_ptr(), name.len()) } { 0 => None, h => Some(WorkQueue(h)) }
    }
    /// Any context. Err = kernel errno.
    pub fn queue(&self, f: extern "C" fn(usize), ctx: usize) -> Result<(), i32> {
        match unsafe { sys::kapi_wq_queue(owner(), self.0, Some(f), ctx) } { 0 => Ok(()), e => Err(e) }
    }
    pub fn flush(&self) -> Result<(), i32> { match unsafe { sys::kapi_wq_flush(owner(), self.0) } { 0 => Ok(()), e => Err(e) } }
    pub fn destroy(self) -> Result<(), i32> { match unsafe { sys::kapi_wq_destroy(owner(), self.0) } { 0 => Ok(()), e => Err(e) } }
    pub fn raw(&self) -> usize { self.0 }
    /// A handle value the kernel never issued (owner-check tests).
    pub fn from_raw(h: usize) -> WorkQueue { WorkQueue(h) }
}
pub fn queue_system(f: extern "C" fn(usize), ctx: usize) -> Result<(), i32> {
    match unsafe { sys::kapi_wq_queue_system(owner(), Some(f), ctx) } { 0 => Ok(()), e => Err(e) }
}
pub fn flush_system() -> Result<(), i32> { match unsafe { sys::kapi_wq_flush_system(owner()) } { 0 => Ok(()), e => Err(e) } }

pub fn sleep_ns(ns: u64) { unsafe { sys::kapi_sleep_ns(ns) } }
pub fn cond_resched() { unsafe { sys::kapi_cond_resched() } }
pub fn active_cpu_count() -> u32 { unsafe { sys::kapi_active_cpu_count() } }
pub fn realtime_ns() -> u64 { unsafe { sys::kapi_realtime_ns() } }
/// TSC rate in kHz (0 when unknown).
pub fn tsc_khz() -> u64 { unsafe { sys::kapi_tsc_khz() } }
pub fn current_tgid() -> u32 { unsafe { sys::kapi_current_tgid() } }
pub fn current_euid() -> u32 { unsafe { sys::kapi_current_euid() } }
/// A SIGKILL is pending or the process is ending: a long loop in the kernel gives up.
pub fn fatal_signal_pending() -> bool { unsafe { sys::kapi_fatal_signal_pending() } }
pub fn host_capable(cap: u32) -> bool { unsafe { sys::kapi_host_capable(cap) } }
pub fn exe_path() -> Option<String> {
    let mut b = [0u8; 256];
    let n = unsafe { sys::kapi_exe_path(b.as_mut_ptr(), b.len()) };
    if n < 0 { return None; }
    Some(String::from_utf8_lossy(&b[..n as usize]).into_owned())
}
/// The current task must leave the code up to [`must_finish_end`] before a kill of its process may reap it (it holds a lock
/// the kernel does not know). Pairs nest.
pub fn must_finish_begin() { unsafe { sys::kapi_must_finish_begin() } }
pub fn must_finish_end() { unsafe { sys::kapi_must_finish_end() } }
pub fn in_irq() -> bool { unsafe { sys::kapi_in_irq() } }
pub fn can_sleep() -> bool { unsafe { sys::kapi_can_sleep() } }
pub fn atomic_depth() -> u32 { unsafe { sys::kapi_atomic_depth() } }
pub fn sleep_forbidden_reason() -> Option<String> {
    let mut b = [0u8; 96];
    match unsafe { sys::kapi_sleep_forbidden_reason(b.as_mut_ptr(), b.len()) } {
        n if n <= 0 => None,
        n => Some(String::from_utf8_lossy(&b[..n as usize]).into_owned()),
    }
}
pub fn phys_end() -> u64 { unsafe { sys::kapi_phys_end() } }
/// Give back up to `want` clean page-cache pages below `limit`. Task context, no spin lock held.
pub fn page_reclaim_below(want: usize, limit: usize) -> usize { unsafe { sys::kapi_page_reclaim_below(want, limit as u64) } }
pub fn max_order() -> u32 { unsafe { sys::kapi_max_order() } }
pub fn kva_in_window(va: usize) -> bool { unsafe { sys::kapi_kva_in_window(va) } }
pub fn kva_stats() -> [u64; 3] { let mut o = [0u64; 3]; unsafe { sys::kapi_kva_stats(o.as_mut_ptr()) }; o }
pub fn atomic_alloc(size: usize, align: usize) -> *mut u8 { unsafe { sys::kapi_atomic_alloc(size, align) } }
pub fn atomic_free(p: *mut u8) -> bool { unsafe { sys::kapi_atomic_free(p) } }

/// Console surface hold. Err = kernel errno (-16 another module holds it).
pub fn fb_hw_hold(on: bool) -> Result<u32, i32> { match unsafe { sys::kapi_fb_hw_hold(owner(), on) } { n if n < 0 => Err(n), n => Ok(n as u32) } }
/// Mark the GPU bring-up thread running (`rmmod` is refused with EBUSY while set).
pub fn bringup_busy(on: bool) { unsafe { sys::kapi_nv_bringup(owner(), on); } }
pub fn fb_hw_held() -> bool { unsafe { sys::kapi_fb_hw_held() } }
pub fn fb_scanout_claim(open_id: u32) -> Result<(), i32> { match unsafe { sys::kapi_fb_scanout_claim(owner(), open_id) } { 0 => Ok(()), e => Err(e) } }
pub fn fb_scanout_release(open_id: u32) -> Result<(), i32> { match unsafe { sys::kapi_fb_scanout_release(owner(), open_id) } { 0 => Ok(()), e => Err(e) } }

/// `/proc/nvrm_state` values; only the module named `nvidia` may set them.
pub mod nvrm_state {
    use super::*;
    pub const ABSENT: u32 = 0;
    pub const PROBING: u32 = 1;
    pub const READY: u32 = 2;
    pub const FAILED: u32 = 3;
    pub fn set(v: u32) -> Result<(), i32> { match unsafe { sys::kapi_nvrm_state_set(owner(), v) } { 0 => Ok(()), e => Err(e) } }
    pub fn finish_probing(to: u32) -> Result<(), i32> { match unsafe { sys::kapi_nvrm_state_finish_probing(owner(), to) } { 0 => Ok(()), e => Err(e) } }
}

pub fn late_start_register(f: extern "C" fn()) -> Result<(), i32> {
    match unsafe { sys::kapi_late_start_register(owner(), Some(f)) } { 0 => Ok(()), e => Err(e) }
}
pub fn gpu_kexec_register(f: extern "C" fn(*mut u8, usize, *mut u32) -> i32) -> Result<(), i32> {
    match unsafe { sys::kapi_gpu_kexec_register(owner(), Some(f)) } { 0 => Ok(()), e => Err(e) }
}
pub fn rsdp_phys() -> u64 { unsafe { sys::kapi_rsdp_phys() } }
pub fn klog_flush() { unsafe { sys::kapi_klog_flush() } }
pub fn alloc_bo_obj() -> u32 { unsafe { sys::kapi_alloc_bo_obj() } }
pub fn fence_wait_stats_take() -> [u64; 5] { let mut o = [0u64; 5]; unsafe { sys::kapi_fence_wait_stats_take(o.as_mut_ptr()) }; o }
pub fn ext_frame_stats_take() -> Vec<u64> {
    let mut o = [0u64; 10];
    let n = unsafe { sys::kapi_ext_frame_stats_take(o.as_mut_ptr(), o.len()) };
    o[..n].to_vec()
}
pub fn sync_file_pending() -> usize { unsafe { sys::kapi_sync_file_pending() } }

/// Const-constructible, lazily initialised sleeping mutex with the built-in `sched::ksync::KMutex` call shape
/// (`LazyMutex::new(value)`, `lock()` returning a guard), for `static X: LazyMutex<T> = LazyMutex::new(..)`.
/// The kernel mutex handle is created on first use; a racing first user's spare handle is counted in
/// `ksync::HANDLE_LEAKS`. Not usable for the first lock from IRQ context (creating the handle allocates).
pub struct LazyMutex<T>(crate::ksync::KMutex<T>);
unsafe impl<T: Send> Sync for LazyMutex<T> {}
unsafe impl<T: Send> Send for LazyMutex<T> {}
impl<T> LazyMutex<T> {
    pub const fn new(v: T) -> Self { LazyMutex(crate::ksync::KMutex::new("lazymutex", v)) }
    pub fn lock(&self) -> crate::ksync::KMutexGuard<'_, T> { self.0.lock() }
    pub fn try_lock(&self) -> Option<crate::ksync::KMutexGuard<'_, T>> { self.0.try_lock() }
}
