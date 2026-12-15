//! ABI-stable pieces of the virtio-gpu driver: constants and plain types the
//! kernel (DRM layer, servers/drm) shares with the driver. Pure; no statics.
//! (modsplit-vg VG1a.)

#[repr(C)]
#[derive(Copy, Clone, Default)]
pub struct SharedMemRegion {
    /// Shared-memory region id (`shmid`) — see `VIRTIO_GPU_SHM_ID_*`.
    pub id: u8,
    /// Physical base of the window (BAR base + capability offset).
    pub phys: u64,
    /// Window length in bytes.
    pub len: u64,
}

// ── Shared-memory region ids (virtio_gpu.h) ──────────────────────────────────
pub const VIRTIO_GPU_SHM_ID_UNDEFINED: u8 = 0;
pub const VIRTIO_GPU_SHM_ID_HOST_VISIBLE: u8 = 1;

// ── Blob memory / flags ──────────────────────────────────────────────────────
pub const VIRTIO_GPU_BLOB_MEM_GUEST: u32 = 0x0001;
pub const VIRTIO_GPU_BLOB_MEM_HOST3D: u32 = 0x0002;
pub const VIRTIO_GPU_BLOB_MEM_HOST3D_GUEST: u32 = 0x0003;
pub const VIRTIO_GPU_BLOB_FLAG_USE_MAPPABLE: u32 = 0x0001;
pub const VIRTIO_GPU_BLOB_FLAG_USE_SHAREABLE: u32 = 0x0002;
/// `enum virtio_gpu_formats`, the subset this KMS can hand SET_SCANOUT_BLOB.
/// Named after the fourcc each one is the host-side spelling of.
pub const VIRTIO_GPU_FORMAT_B8G8R8A8_UNORM: u32 = 1;   // DRM_FORMAT_ARGB8888
pub const VIRTIO_GPU_FORMAT_B8G8R8X8_UNORM: u32 = 2;   // DRM_FORMAT_XRGB8888
pub const VIRTIO_GPU_FORMAT_R8G8B8A8_UNORM: u32 = 67;  // DRM_FORMAT_ABGR8888
pub const VIRTIO_GPU_FORMAT_R8G8B8X8_UNORM: u32 = 134; // DRM_FORMAT_XBGR8888

// ── RESOURCE_MAP_BLOB `map_info` (cache type the host wants the guest to use) ─
// virtio_gpu.h: VIRTIO_GPU_MAP_CACHE_*.  The low nibble is the cache type.
pub const VIRTIO_GPU_MAP_CACHE_MASK: u32 = 0x0f;
pub const VIRTIO_GPU_MAP_CACHE_NONE: u32 = 0x00;
pub const VIRTIO_GPU_MAP_CACHE_CACHED: u32 = 0x01;
pub const VIRTIO_GPU_MAP_CACHE_UNCACHED: u32 = 0x02;
pub const VIRTIO_GPU_MAP_CACHE_WC: u32 = 0x03;

/// Cursor image geometry the host requires (see virtio_gpu.rs).
pub const CURSOR_W: u32 = 64;
pub const CURSOR_H: u32 = 64;

/// `submit_3d` failure: Busy = retired-ahead ceiling (EAGAIN), Other = EIO.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Submit3dErr { Busy, Other, BadRing, Canceled }


// Feature bits (virtio_gpu.h).
pub const VIRTIO_GPU_F_VIRGL: u32 = 0;
pub const VIRTIO_GPU_F_EDID: u32 = 1;
pub const VIRTIO_GPU_F_RESOURCE_UUID: u32 = 2;
pub const VIRTIO_GPU_F_RESOURCE_BLOB: u32 = 3;
pub const VIRTIO_GPU_F_CONTEXT_INIT: u32 = 4;

/// Statistic ids readable through `vgpu::stat` (control-queue census).
#[repr(u32)]
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum VgStat {
    CtxChainsParked,
    CtxOrphansNow,
    CtxChainsReclaimed,
    CtxFencesAbandoned,
    FencesWrittenOff,
    CtxsLostTotal,
    CtrlqCmds,
    CtrlqSpinUs,
    CtrlqSpinMaxUs,
    CtrlqTimeouts,
    CtrlqAsync,
    CtrlqSync,
    CtrlqAsyncLatUs,
    CtrlqAsyncLatMaxUs,
    CtrlqRoomWaits,
    CtrlqAsyncRefused,
    CtrlqIrqs,
    CtrlqParked,
    IntxSpurious,
    CtrlqParkKicks,
    CtrlqUnlockedWaits,
    CtrlqParkStranded,
    CtrlqLostWakes,
}

/// The four hot atomics shared between the kernel (DRM present/poll paths) and the driver. The
/// kernel owns the one instance (`vgpu_shared::SHARED`); a module gets its address from
/// `kapi_vgpu_register`.
#[repr(C)]
pub struct VgShared {
    pub fence_event_pending: core::sync::atomic::AtomicBool,
    pub last_present_fence: core::sync::atomic::AtomicU64,
    pub gpu_fence_floor: core::sync::atomic::AtomicU64,
    pub fence_floor_epoch: core::sync::atomic::AtomicU64,
}
impl VgShared {
    pub const fn new() -> Self {
        use core::sync::atomic::{AtomicBool, AtomicU64};
        VgShared {
            fence_event_pending: AtomicBool::new(false),
            last_present_fence: AtomicU64::new(0),
            gpu_fence_floor: AtomicU64::new(0),
            fence_floor_epoch: AtomicU64::new(0),
        }
    }
}

/// `KVirtioGpuOps::lock` mode: the lock is dropped across host round trips.
pub const LOCK_SYNC: u32 = 0;
/// `KVirtioGpuOps::lock` mode: the lock is held across waits.
pub const LOCK_HELD: u32 = 1;
/// `KVirtioGpuOps::lock` mode: like `LOCK_HELD` but never blocks (returns false when busy). Panic path.
pub const LOCK_HELD_TRY: u32 = 2;
/// Inline guard storage the kernel provides to the module (per acquisition).
///
/// The kernel's `SyncGuard` / `HeldGuard` wrappers MOVE by value (returned from `lock_sync`/`lock_held`,
/// passed into callees), so whatever `lock` stores here must stay valid when the buffer is copied to a new
/// address: plain data and pointers to heap/static objects only, never a pointer to the buffer itself and
/// never a type whose address matters. `unlock` receives the buffer at its final address.
pub type GuardBuf = [u64; 4];
pub const GUARD_BUF_SIZE: usize = core::mem::size_of::<GuardBuf>();
pub const KVIRTIO_GPU_ABI_VERSION: u32 = 1;

/// `submit_3d` error codes (negative returns of `KVirtioGpuOps::submit_3d`).
pub const SUBMIT_BUSY: i32 = -11;
pub const SUBMIT_OTHER: i32 = -5;
pub const SUBMIT_BADRING: i32 = -22;
pub const SUBMIT_CANCELED: i32 = -125;

/// One scatter entry of `attach_backing_sg`.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct SgEnt { pub addr: u64, pub len: u32, pub _pad: u32 }

/// Operations table the virtio-gpu module hands to the kernel (`kapi_vgpu_register`).
/// Guard ops take the buffer `lock` filled; 0/true = ok, negative = -errno unless noted.
#[repr(C)]
pub struct KVirtioGpuOps {
    pub size: u32,
    pub version: u32,
    pub guard_size: u32,
    pub _pad: u32,
    // lock / unlock
    pub lock: extern "C" fn(mode: u32, buf: *mut GuardBuf) -> bool,
    pub unlock: extern "C" fn(buf: *mut GuardBuf),
    // guard ops: queries
    pub has_feature: extern "C" fn(*mut GuardBuf, bit: u32) -> bool,
    pub shared_mem_region: extern "C" fn(*mut GuardBuf, out: *mut SharedMemRegion) -> bool,
    pub current_scanout: extern "C" fn(*mut GuardBuf) -> u32,
    pub scanout_configured: extern "C" fn(*mut GuardBuf) -> bool,
    pub num_capsets: extern "C" fn(*mut GuardBuf) -> u32,
    pub inflight_census: extern "C" fn(*mut GuardBuf, out: *mut [u32; 2]),
    // guard ops: resources and scanout
    pub alloc_resource_id: extern "C" fn(*mut GuardBuf) -> u32,
    pub flush: extern "C" fn(*mut GuardBuf, res: u32, x: u32, y: u32, w: u32, h: u32) -> bool,
    pub resource_flush: extern "C" fn(*mut GuardBuf, res: u32, x: u32, y: u32, w: u32, h: u32) -> bool,
    pub ctx_attach_resource: extern "C" fn(*mut GuardBuf, ctx: u32, res: u32) -> bool,
    pub ctx_detach_resource: extern "C" fn(*mut GuardBuf, ctx: u32, res: u32) -> bool,
    pub set_scanout: extern "C" fn(*mut GuardBuf, res: u32, w: u32, h: u32) -> bool,
    pub set_scanout_resource: extern "C" fn(*mut GuardBuf, res: u32, w: u32, h: u32) -> bool,
    pub set_scanout_blob: extern "C" fn(*mut GuardBuf, res: u32, w: u32, h: u32, format: u32, stride: u32, offset: u32) -> bool,
    pub disable_scanout: extern "C" fn(*mut GuardBuf) -> bool,
    /// Returns 0 (fence id in `*out_fence`) or one of the `SUBMIT_*` codes. `ring` < 0: none.
    pub submit_3d: extern "C" fn(*mut GuardBuf, ctx: u32, cmds: *const u8, len: usize, ring: i32, out_fence: *mut u64) -> i32,
    pub transfer_3d: extern "C" fn(*mut GuardBuf, to_host: bool, ctx: u32, res: u32, bx: *const [u32; 6], offset: u64, level: u32, stride: u32, layer_stride: u32, out_fence: *mut u64) -> i32,
    pub fence_retired_now: extern "C" fn(*mut GuardBuf, id: u64) -> bool,
    pub ctx_fences_outstanding_now: extern "C" fn(*mut GuardBuf, ctx: u32) -> usize,
    pub create_resource_2d: extern "C" fn(*mut GuardBuf, res: u32, w: u32, h: u32) -> bool,
    pub create_resource_3d_full: extern "C" fn(*mut GuardBuf, res: u32, target: u32, format: u32, bind: u32, w: u32, h: u32, depth: u32, array_size: u32, last_level: u32, nr_samples: u32, flags: u32) -> bool,
    pub attach_backing_sg: extern "C" fn(*mut GuardBuf, res: u32, ents: *const SgEnt, n: usize) -> bool,
    pub get_capset_info: extern "C" fn(*mut GuardBuf, index: u32, out: *mut [u32; 3]) -> i32,
    /// Fills `out` (capacity `cap`); returns the length or -errno.
    pub get_capset: extern "C" fn(*mut GuardBuf, id: u32, version: u32, out: *mut u8, cap: usize) -> i32,
    pub ctx_create: extern "C" fn(*mut GuardBuf, capset_id: u32, name: *const u8, name_len: usize, out_ctx: *mut u32) -> i32,
    pub ctx_destroy: extern "C" fn(*mut GuardBuf, ctx: u32) -> bool,
    pub resource_create_blob: extern "C" fn(*mut GuardBuf, ctx: u32, res: u32, blob_mem: u32, blob_flags: u32, blob_id: u64, size: u64, has_backing: bool, back_addr: u64, back_len: u32) -> i32,
    pub resource_map_blob: extern "C" fn(*mut GuardBuf, res: u32, offset: u64, out_map_info: *mut u32) -> i32,
    pub resource_unref: extern "C" fn(*mut GuardBuf, res: u32) -> bool,
    pub resource_unmap_blob: extern "C" fn(*mut GuardBuf, res: u32) -> bool,
    // global ops (no guard)
    pub present: extern "C" fn() -> bool,
    pub virgl_negotiated: extern "C" fn() -> bool,
    pub fence_done: extern "C" fn(id: u64) -> bool,
    pub fences_retired_ahead: extern "C" fn() -> u64,
    pub irq_armed: extern "C" fn() -> bool,
    pub ctrlq_tick: extern "C" fn() -> bool,
    pub set_park_spin_us: extern "C" fn(us: u64) -> u64,
    /// Returns the EDID length copied into `out`, or -1.
    pub primary_edid: extern "C" fn(out: *mut u8, cap: usize) -> isize,
    pub mark_host_rendered: extern "C" fn(res: u32),
    pub unmark_host_rendered: extern "C" fn(res: u32),
    pub is_host_rendered: extern "C" fn(res: u32) -> bool,
    pub cursor_update: extern "C" fn(px: *const u8, len: usize, hot_x: u32, hot_y: u32, x: u32, y: u32) -> bool,
    pub cursor_move: extern "C" fn(x: u32, y: u32) -> bool,
    pub cursor_hide: extern "C" fn() -> bool,
    /// `VgStat` id -> value.
    pub stat: extern "C" fn(id: u32) -> u64,
    pub wait_hist: extern "C" fn(i: u32) -> u64,
    pub console_bind: extern "C" fn(w: *mut u32, h: *mut u32) -> bool,
    /// Writes the fence-stats text; returns the length (<= cap).
    pub fence_stats_text: extern "C" fn(out: *mut u8, cap: usize) -> usize,
    pub fence_hold_active: extern "C" fn() -> bool,
    pub fence_hold_set: extern "C" fn(mode: u32),
}
