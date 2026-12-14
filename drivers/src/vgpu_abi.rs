//! ABI-stable pieces of the virtio-gpu driver: constants and plain types the
//! kernel (DRM layer, servers/drm) shares with the driver. Pure; no statics.
//! (modsplit-vg VG1a.)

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
