//! `drivers::vgpu`: the one path through which the kernel reaches the
//! virtio-gpu driver (modsplit-vg VG1a). With VIRTIO_GPU=y every item here is
//! `#[inline(always)]` forwarding to `virtio_gpu`, so the generated code is the
//! one the call sites had before; the guards are `repr(transparent)` newtypes.
//! No ops table yet. Lock sites keep their bodies; only the held type changes.

use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use crate::virtio_gpu::{self as vg, GpuGuard, GpuLocked, GpuSync, VirtioGpuDevice};
pub use crate::vgpu_abi::*;

/// `lock_gpu()`: the lock is dropped across host round trips.
#[repr(transparent)]
pub struct SyncGuard(GpuLocked);

/// `VIRTIO_GPU.lock()`: held across waits. Only constructed with a device present.
#[repr(transparent)]
pub struct HeldGuard(GpuGuard);

#[inline(always)]
#[track_caller]
pub fn lock_sync() -> Option<SyncGuard> {
    // `SyncGuard` is `repr(transparent)` over `GpuLocked`: reinterpret the
    // returned Option in place (`.map` copied the 48-byte guard).
    unsafe { core::mem::transmute::<Option<GpuLocked>, Option<SyncGuard>>(vg::lock_gpu()) }
}

#[inline(always)]
#[track_caller]
pub fn lock_held() -> Option<HeldGuard> {
    let g = vg::VIRTIO_GPU.lock();
    if g.is_none() { return None; }
    Some(HeldGuard(g))
}

impl HeldGuard {
    #[inline(always)]
    fn d(&mut self) -> &mut VirtioGpuDevice {
        // Constructed only when the device is present, and nothing takes it
        // while the lock is held.
        match self.0.as_mut() { Some(d) => d, None => unsafe { core::hint::unreachable_unchecked() } }
    }
    #[inline(always)]
    fn r(&self) -> &VirtioGpuDevice {
        match self.0.as_ref() { Some(d) => d, None => unsafe { core::hint::unreachable_unchecked() } }
    }
}

/// Methods that are inherent on the device (guard deref reaches them).
macro_rules! dev_methods {
    ($( fn $name:ident(&mut self $(, $a:ident : $t:ty)*) -> $r:ty; )*) => {
        impl SyncGuard { $(
            #[inline(always)]
            pub fn $name(&mut self $(, $a: $t)*) -> $r { (*self.0).$name($($a),*) }
        )* }
        impl HeldGuard { $(
            #[inline(always)]
            pub fn $name(&mut self $(, $a: $t)*) -> $r { self.d().$name($($a),*) }
        )* }
    };
}
macro_rules! dev_ref_methods {
    ($( fn $name:ident(&self $(, $a:ident : $t:ty)*) -> $r:ty; )*) => {
        impl SyncGuard { $(
            #[inline(always)]
            pub fn $name(&self $(, $a: $t)*) -> $r { (*self.0).$name($($a),*) }
        )* }
        impl HeldGuard { $(
            #[inline(always)]
            pub fn $name(&self $(, $a: $t)*) -> $r { self.r().$name($($a),*) }
        )* }
    };
}

dev_ref_methods! {
    fn has_feature(&self, bit: u32) -> bool;
    fn shared_mem_region(&self) -> Option<SharedMemRegion>;
    fn current_scanout(&self) -> u32;
    fn scanout_configured(&self) -> bool;
    fn num_capsets(&self) -> u32;
    fn inflight_census(&self) -> (u32, u32);
}

dev_methods! {
    fn alloc_resource_id(&mut self) -> u32;
    fn flush(&mut self, resource_id: u32, x: u32, y: u32, width: u32, height: u32) -> bool;
    fn resource_flush(&mut self, resource_id: u32, x: u32, y: u32, width: u32, height: u32) -> bool;
    fn ctx_attach_resource(&mut self, ctx_id: u32, resource_id: u32) -> bool;
    fn ctx_detach_resource(&mut self, ctx_id: u32, resource_id: u32) -> bool;
    fn set_scanout(&mut self, resource_id: u32, width: u32, height: u32) -> bool;
    fn set_scanout_resource(&mut self, resource_id: u32, width: u32, height: u32) -> bool;
    fn set_scanout_blob(&mut self, resource_id: u32, width: u32, height: u32, format: u32, stride: u32, offset: u32) -> bool;
    fn disable_scanout(&mut self) -> bool;
    fn submit_3d(&mut self, ctx_id: u32, cmds: &[u8], ring_idx: Option<u8>) -> Result<u64, Submit3dErr>;
    fn transfer_3d(&mut self, to_host: bool, ctx_id: u32, resource_id: u32, bx: [u32; 6], offset: u64, level: u32, stride: u32, layer_stride: u32) -> Result<u64, ()>;
    fn fence_retired_now(&mut self, id: u64) -> bool;
    fn ctx_fences_outstanding_now(&mut self, ctx_id: u32) -> usize;
}

/// Methods provided by the `GpuSync` trait: on `SyncGuard` they run through
/// `GpuLocked` (lock dropped across the host wait), on `HeldGuard` through the
/// bare device (lock held), exactly as before.
macro_rules! sync_methods {
    ($( fn $name:ident(&mut self $(, $a:ident : $t:ty)*) -> $r:ty; )*) => {
        impl SyncGuard { $(
            #[inline(always)]
            pub fn $name(&mut self $(, $a: $t)*) -> $r { GpuSync::$name(&mut self.0 $(, $a)*) }
        )* }
        impl HeldGuard { $(
            #[inline(always)]
            pub fn $name(&mut self $(, $a: $t)*) -> $r { GpuSync::$name(self.d() $(, $a)*) }
        )* }
    };
}

sync_methods! {
    fn create_resource_2d(&mut self, resource_id: u32, width: u32, height: u32) -> bool;
    fn create_resource_3d_full(&mut self, resource_id: u32, target: u32, format: u32, bind: u32, width: u32, height: u32, depth: u32, array_size: u32, last_level: u32, nr_samples: u32, flags: u32) -> bool;
    fn attach_backing_sg(&mut self, resource_id: u32, ents: &[(u64, u32)]) -> bool;
    fn attach_backing(&mut self, resource_id: u32, phys_addr: u64, size: u32) -> bool;
    fn get_capset_info(&mut self, capset_index: u32) -> Result<(u32, u32, u32), ()>;
    fn get_capset(&mut self, capset_id: u32, capset_version: u32, max_size: usize) -> Result<Vec<u8>, ()>;
    fn ctx_create(&mut self, capset_id: u32, debug_name: &str) -> Result<u32, ()>;
    fn ctx_destroy(&mut self, ctx_id: u32) -> bool;
    fn resource_create_blob(&mut self, ctx_id: u32, resource_id: u32, blob_mem: u32, blob_flags: u32, blob_id: u64, size: u64, guest_backing: Option<(u64, u32)>) -> Result<(), ()>;
    fn resource_map_blob(&mut self, resource_id: u32, offset: u64) -> Result<u32, ()>;
    fn resource_unref(&mut self, resource_id: u32) -> bool;
    fn resource_unmap_blob(&mut self, resource_id: u32) -> bool;
    fn find_capset(&mut self, capset_id: u32) -> Option<(u32, u32)>;
}

// ---- lock-free / global entry points ----

#[inline(always)] pub fn present() -> bool { vg::present() }
#[inline(always)] pub fn virgl_negotiated() -> bool { vg::virgl_negotiated() }
#[inline(always)] pub fn fence_done(id: u64) -> bool { vg::fence_done_lockfree(id) }
#[inline(always)] pub fn fences_retired_ahead() -> u64 { vg::fences_retired_ahead() }
#[inline(always)] pub fn irq_armed() -> bool { vg::irq_armed() }
#[inline(always)] pub fn ctrlq_tick() -> bool { vg::ctrlq_tick() }
#[inline(always)] pub fn set_park_spin_us(us: u64) -> u64 { vg::set_park_spin_us(us) }
#[inline(always)] pub fn set_fence_event_hook(f: fn() -> bool) { vg::set_fence_event_hook(f) }
#[inline(always)] pub fn primary_edid() -> Option<Vec<u8>> { vg::primary_edid() }
#[inline(always)] pub fn mark_host_rendered(res_id: u32) { vg::mark_host_rendered(res_id) }
#[inline(always)] pub fn unmark_host_rendered(res_id: u32) { vg::unmark_host_rendered(res_id) }
#[inline(always)] pub fn is_host_rendered(res_id: u32) -> bool { vg::is_host_rendered(res_id) }
#[inline(always)] pub fn cursor_update(pixels: &[u8], hot_x: u32, hot_y: u32, x: u32, y: u32) -> bool { vg::cursor_update(pixels, hot_x, hot_y, x, y) }
#[inline(always)] pub fn cursor_move(x: u32, y: u32) -> bool { vg::cursor_move(x, y) }
#[inline(always)] pub fn cursor_hide() -> bool { vg::cursor_hide() }

// ---- hot shared atomics (same statics the driver uses) ----

#[inline(always)] pub fn fence_event_pending() -> &'static AtomicBool { &vg::FENCE_EVENT_PENDING }
#[inline(always)] pub fn last_present_fence() -> &'static AtomicU64 { &vg::LAST_PRESENT_FENCE }
#[inline(always)] pub fn gpu_fence_floor() -> &'static AtomicU64 { &vg::GPU_FENCE_FLOOR }
#[inline(always)] pub fn fence_floor_epoch() -> &'static AtomicU64 { &vg::FENCE_FLOOR_EPOCH }

// ---- statistics (read for /proc text and DRM getparam debug slots) ----

#[inline(always)]
pub fn stat(id: VgStat) -> u64 {
    match id {
        VgStat::CtxChainsParked => vg::CTX_CHAINS_PARKED.load(Ordering::Relaxed),
        VgStat::CtxOrphansNow => vg::CTX_ORPHANS_NOW.load(Ordering::Relaxed),
        VgStat::CtxChainsReclaimed => vg::CTX_CHAINS_RECLAIMED.load(Ordering::Relaxed),
        VgStat::CtxFencesAbandoned => vg::CTX_FENCES_ABANDONED.load(Ordering::Relaxed),
        VgStat::FencesWrittenOff => vg::FENCES_WRITTEN_OFF.load(Ordering::Relaxed),
        VgStat::CtxsLostTotal => vg::CTXS_LOST_TOTAL.load(Ordering::Relaxed),
        VgStat::CtrlqCmds => crate::virtio_gpu::CTRLQ_CMDS.load(Ordering::Relaxed),
        VgStat::CtrlqSpinUs => crate::virtio_gpu::CTRLQ_SPIN_US.load(Ordering::Relaxed),
        VgStat::CtrlqSpinMaxUs => crate::virtio_gpu::CTRLQ_SPIN_MAX_US.load(Ordering::Relaxed),
        VgStat::CtrlqTimeouts => crate::virtio_gpu::CTRLQ_TIMEOUTS.load(Ordering::Relaxed),
        VgStat::CtrlqAsync => crate::virtio_gpu::CTRLQ_ASYNC.load(Ordering::Relaxed),
        VgStat::CtrlqSync => crate::virtio_gpu::CTRLQ_SYNC.load(Ordering::Relaxed),
        VgStat::CtrlqAsyncLatUs => crate::virtio_gpu::CTRLQ_ASYNC_LAT_US.load(Ordering::Relaxed),
        VgStat::CtrlqAsyncLatMaxUs => crate::virtio_gpu::CTRLQ_ASYNC_LAT_MAX_US.load(Ordering::Relaxed),
        VgStat::CtrlqRoomWaits => crate::virtio_gpu::CTRLQ_ROOM_WAITS.load(Ordering::Relaxed),
        VgStat::CtrlqAsyncRefused => crate::virtio_gpu::CTRLQ_ASYNC_REFUSED.load(Ordering::Relaxed),
        VgStat::CtrlqIrqs => crate::virtio_gpu::CTRLQ_IRQS.load(Ordering::Relaxed),
        VgStat::CtrlqParked => crate::virtio_gpu::CTRLQ_PARKED.load(Ordering::Relaxed),
        VgStat::IntxSpurious => crate::virtio_gpu::INTX_SPURIOUS.load(Ordering::Relaxed),
        VgStat::CtrlqParkKicks => crate::virtio_gpu::CTRLQ_PARK_KICKS.load(Ordering::Relaxed),
        VgStat::CtrlqUnlockedWaits => crate::virtio_gpu::CTRLQ_UNLOCKED_WAITS.load(Ordering::Relaxed),
        VgStat::CtrlqParkStranded => crate::virtio_gpu::CTRLQ_PARK_STRANDED.load(Ordering::Relaxed),
        VgStat::CtrlqLostWakes => crate::virtio_gpu::CTRLQ_LOST_WAKES.load(Ordering::Relaxed),
    }
}

/// Control-queue wait histogram bucket `i` (0..5).
#[inline(always)]
pub fn wait_hist(i: usize) -> u64 { vg::CTRLQ_WAIT_HIST[i].load(Ordering::Relaxed) }
pub const WAIT_HIST_LEN: usize = 5;

#[inline(always)]
pub fn order_for_bytes(bytes: usize) -> usize { vg::order_for_bytes(bytes) }

// ---- console / KMS bind, stats text (VG1b) ----

pub const CURSOR_DEBUG: bool = vg::CURSOR_DEBUG;
#[inline(always)] pub fn init() { vg::init() }
#[inline(always)] pub fn cursor_selftest() -> bool { vg::cursor_selftest() }
/// KMS console bind: reuse/create the RAM-backed scanout; false = no device.
#[inline(always)] pub fn console_bind(w: &mut u32, h: &mut u32) -> bool { vg::console_bind(w, h) }
/// Early console framebuffer on a bootloader-FB-less boot (aarch64).
#[inline(always)]
pub fn console_setup(w: u32, h: u32) -> Option<(u64, usize, u32, u32, u32)> { vg::setup_console_framebuffer(w, h) }
#[inline(always)] pub fn fence_stats_text(s: &mut alloc::string::String) { vg::fence_stats_text(s) }
#[inline(always)] pub fn fence_hold_active() -> bool { vg::fence_hold_active() }
#[inline(always)] pub fn fence_hold_set(mode: u32) { vg::fence_hold_set(mode) }
#[inline(always)] pub fn ctrlq_msix_vector() -> u8 { vg::MSIX_VECTOR_CTRLQ.load(Ordering::Acquire) }
