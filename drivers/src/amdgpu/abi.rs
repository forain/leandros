//! The amdgpu UAPI structs and constants (`include/uapi/drm/amdgpu_drm.h`, Linux 6.12+ /
//! libdrm 2.4.134), `#[repr(C)]`, no kernel dependencies: the kernel module and the host
//! tests (`drivers/amdgpu-tests`, byte-exact against the C header's sizeof/offsetof) share
//! this file. Unions are flattened to the largest member (`*_UNION_SIZE`); a union's out
//! side is written over the start of the in side by the caller.

pub const DRM_COMMAND_BASE: u32 = 0x40;
pub const NR_GEM_CREATE: u32 = 0x00;
pub const NR_GEM_MMAP: u32 = 0x01;
pub const NR_CTX: u32 = 0x02;
pub const NR_BO_LIST: u32 = 0x03;
pub const NR_CS: u32 = 0x04;
pub const NR_INFO: u32 = 0x05;
pub const NR_GEM_METADATA: u32 = 0x06;
pub const NR_GEM_WAIT_IDLE: u32 = 0x07;
pub const NR_GEM_VA: u32 = 0x08;
pub const NR_WAIT_CS: u32 = 0x09;
pub const NR_GEM_OP: u32 = 0x10;
pub const NR_GEM_USERPTR: u32 = 0x11;
pub const NR_WAIT_FENCES: u32 = 0x12;
pub const NR_VM: u32 = 0x13;
pub const NR_FENCE_TO_HANDLE: u32 = 0x14;
pub const NR_SCHED: u32 = 0x15;
pub const NR_USERQ: u32 = 0x16;
pub const NR_USERQ_SIGNAL: u32 = 0x17;
pub const NR_USERQ_WAIT: u32 = 0x18;

pub const IOC_WRITE: u32 = 1;
pub const IOC_READ: u32 = 2;
/// `_IOC(dir, 'd', nr, size)` as the DRM_IOW/DRM_IOWR macros build it.
pub const fn drm_ioc(dir: u32, nr: u32, size: u32) -> u32 { dir << 30 | size << 16 | (b'd' as u32) << 8 | nr }
pub const fn ioc_size(cmd: u32) -> u32 { (cmd >> 16) & 0x3fff }

pub const AMDGPU_GEM_DOMAIN_CPU: u64 = 0x1;
pub const AMDGPU_GEM_DOMAIN_GTT: u64 = 0x2;
pub const AMDGPU_GEM_DOMAIN_VRAM: u64 = 0x4;
pub const AMDGPU_GEM_DOMAIN_GDS: u64 = 0x8;
pub const AMDGPU_GEM_DOMAIN_GWS: u64 = 0x10;
pub const AMDGPU_GEM_DOMAIN_OA: u64 = 0x20;
pub const AMDGPU_GEM_DOMAIN_DOORBELL: u64 = 0x40;
pub const AMDGPU_GEM_DOMAIN_MASK: u64 = 0x7f;

pub const AMDGPU_GEM_CREATE_CPU_ACCESS_REQUIRED: u64 = 1 << 0;
pub const AMDGPU_GEM_CREATE_NO_CPU_ACCESS: u64 = 1 << 1;
pub const AMDGPU_GEM_CREATE_CPU_GTT_USWC: u64 = 1 << 2;
pub const AMDGPU_GEM_CREATE_VRAM_CLEARED: u64 = 1 << 3;
pub const AMDGPU_GEM_CREATE_VRAM_CONTIGUOUS: u64 = 1 << 5;
pub const AMDGPU_GEM_CREATE_VM_ALWAYS_VALID: u64 = 1 << 6;
pub const AMDGPU_GEM_CREATE_EXPLICIT_SYNC: u64 = 1 << 7;
pub const AMDGPU_GEM_CREATE_CP_MQD_GFX9: u64 = 1 << 8;
pub const AMDGPU_GEM_CREATE_VRAM_WIPE_ON_RELEASE: u64 = 1 << 9;
pub const AMDGPU_GEM_CREATE_ENCRYPTED: u64 = 1 << 10;
pub const AMDGPU_GEM_CREATE_PREEMPTIBLE: u64 = 1 << 11;
pub const AMDGPU_GEM_CREATE_DISCARDABLE: u64 = 1 << 12;
pub const AMDGPU_GEM_CREATE_COHERENT: u64 = 1 << 13;
pub const AMDGPU_GEM_CREATE_UNCACHED: u64 = 1 << 14;
pub const AMDGPU_GEM_CREATE_EXT_COHERENT: u64 = 1 << 15;
/// Every flag bit the header defines (Linux `amdgpu_gem_create_ioctl` rejects the rest).
pub const AMDGPU_GEM_CREATE_VALID: u64 = 0xffef;

#[repr(C)] #[derive(Clone, Copy, Default)]
pub struct GemCreateIn { pub bo_size: u64, pub alignment: u64, pub domains: u64, pub domain_flags: u64 }
pub const GEM_CREATE_UNION_SIZE: usize = 32;

#[repr(C)] #[derive(Clone, Copy, Default)]
pub struct BoListIn { pub operation: u32, pub list_handle: u32, pub bo_number: u32, pub bo_info_size: u32, pub bo_info_ptr: u64 }
#[repr(C)] #[derive(Clone, Copy, Default)]
pub struct BoListEntry { pub bo_handle: u32, pub bo_priority: u32 }
pub const BO_LIST_UNION_SIZE: usize = 24;
pub const AMDGPU_BO_LIST_OP_CREATE: u32 = 0;
pub const AMDGPU_BO_LIST_OP_DESTROY: u32 = 1;
pub const AMDGPU_BO_LIST_OP_UPDATE: u32 = 2;

pub const AMDGPU_CTX_OP_ALLOC_CTX: u32 = 1;
pub const AMDGPU_CTX_OP_FREE_CTX: u32 = 2;
pub const AMDGPU_CTX_OP_QUERY_STATE: u32 = 3;
pub const AMDGPU_CTX_OP_QUERY_STATE2: u32 = 4;
pub const AMDGPU_CTX_OP_GET_STABLE_PSTATE: u32 = 5;
pub const AMDGPU_CTX_OP_SET_STABLE_PSTATE: u32 = 6;
pub const AMDGPU_CTX_PRIORITY_UNSET: i32 = -2048;
pub const AMDGPU_CTX_PRIORITY_VERY_LOW: i32 = -1023;
pub const AMDGPU_CTX_PRIORITY_NORMAL: i32 = 0;
pub const AMDGPU_CTX_PRIORITY_HIGH: i32 = 512;
pub const AMDGPU_CTX_PRIORITY_VERY_HIGH: i32 = 1023;
#[repr(C)] #[derive(Clone, Copy, Default)]
pub struct CtxIn { pub op: u32, pub flags: u32, pub ctx_id: u32, pub priority: i32 }
pub const CTX_UNION_SIZE: usize = 16;

#[repr(C)] #[derive(Clone, Copy, Default)]
pub struct GemMmapIn { pub handle: u32, pub pad: u32 }
pub const GEM_MMAP_UNION_SIZE: usize = 8;

#[repr(C)] #[derive(Clone, Copy, Default)]
pub struct GemWaitIdleIn { pub handle: u32, pub flags: u32, pub timeout: u64 }
pub const GEM_WAIT_IDLE_UNION_SIZE: usize = 16;

#[repr(C)] #[derive(Clone, Copy)]
pub struct GemMetadataData { pub flags: u64, pub tiling_info: u64, pub data_size_bytes: u32, pub data: [u32; 64] }
#[repr(C)] #[derive(Clone, Copy)]
pub struct GemMetadata { pub handle: u32, pub op: u32, pub data: GemMetadataData }
pub const AMDGPU_GEM_METADATA_OP_SET_METADATA: u32 = 1;
pub const AMDGPU_GEM_METADATA_OP_GET_METADATA: u32 = 2;

#[repr(C)] #[derive(Clone, Copy, Default)]
pub struct WaitCsIn { pub handle: u64, pub timeout: u64, pub ip_type: u32, pub ip_instance: u32, pub ring: u32, pub ctx_id: u32 }
pub const WAIT_CS_UNION_SIZE: usize = 32;

#[repr(C)] #[derive(Clone, Copy, Default)]
pub struct Fence { pub ctx_id: u32, pub ip_type: u32, pub ip_instance: u32, pub ring: u32, pub seq_no: u64 }
#[repr(C)] #[derive(Clone, Copy, Default)]
pub struct WaitFencesIn { pub fences: u64, pub fence_count: u32, pub wait_all: u32, pub timeout_ns: u64 }
pub const WAIT_FENCES_UNION_SIZE: usize = 24;

#[repr(C)] #[derive(Clone, Copy, Default)]
pub struct GemOp { pub handle: u32, pub op: u32, pub value: u64 }
pub const AMDGPU_GEM_OP_GET_GEM_CREATE_INFO: u32 = 0;
pub const AMDGPU_GEM_OP_SET_PLACEMENT: u32 = 1;

pub const AMDGPU_VA_OP_MAP: u32 = 1;
pub const AMDGPU_VA_OP_UNMAP: u32 = 2;
pub const AMDGPU_VA_OP_CLEAR: u32 = 3;
pub const AMDGPU_VA_OP_REPLACE: u32 = 4;
pub const AMDGPU_VM_DELAY_UPDATE: u32 = 1 << 0;
pub const AMDGPU_VM_PAGE_READABLE: u32 = 1 << 1;
pub const AMDGPU_VM_PAGE_WRITEABLE: u32 = 1 << 2;
pub const AMDGPU_VM_PAGE_EXECUTABLE: u32 = 1 << 3;
pub const AMDGPU_VM_PAGE_PRT: u32 = 1 << 4;
pub const AMDGPU_VM_MTYPE_MASK: u32 = 0xf << 5;
pub const AMDGPU_VM_PAGE_NOALLOC: u32 = 1 << 9;
#[repr(C)] #[derive(Clone, Copy, Default)]
pub struct GemVa {
    pub handle: u32, pub pad: u32, pub operation: u32, pub flags: u32,
    pub va_address: u64, pub offset_in_bo: u64, pub map_size: u64, pub vm_timeline_point: u64,
    pub vm_timeline_syncobj_out: u32, pub num_syncobj_handles: u32, pub input_fence_syncobj_handles: u64,
}

pub const AMDGPU_HW_IP_GFX: u32 = 0;
pub const AMDGPU_HW_IP_COMPUTE: u32 = 1;
pub const AMDGPU_HW_IP_DMA: u32 = 2;
pub const AMDGPU_HW_IP_UVD: u32 = 3;
pub const AMDGPU_HW_IP_VCN_DEC: u32 = 6;
pub const AMDGPU_HW_IP_VCN_ENC: u32 = 7;
pub const AMDGPU_HW_IP_VCN_JPEG: u32 = 8;
pub const AMDGPU_HW_IP_NUM: u32 = 10;

pub const AMDGPU_CHUNK_ID_IB: u32 = 0x01;
pub const AMDGPU_CHUNK_ID_FENCE: u32 = 0x02;
pub const AMDGPU_CHUNK_ID_DEPENDENCIES: u32 = 0x03;
pub const AMDGPU_CHUNK_ID_SYNCOBJ_IN: u32 = 0x04;
pub const AMDGPU_CHUNK_ID_SYNCOBJ_OUT: u32 = 0x05;
pub const AMDGPU_CHUNK_ID_BO_HANDLES: u32 = 0x06;
pub const AMDGPU_CHUNK_ID_SCHEDULED_DEPENDENCIES: u32 = 0x07;
pub const AMDGPU_CHUNK_ID_SYNCOBJ_TIMELINE_WAIT: u32 = 0x08;
pub const AMDGPU_CHUNK_ID_SYNCOBJ_TIMELINE_SIGNAL: u32 = 0x09;
pub const AMDGPU_CHUNK_ID_CP_GFX_SHADOW: u32 = 0x0a;
#[repr(C)] #[derive(Clone, Copy, Default)]
pub struct CsChunk { pub chunk_id: u32, pub length_dw: u32, pub chunk_data: u64 }
#[repr(C)] #[derive(Clone, Copy, Default)]
pub struct CsIn { pub ctx_id: u32, pub bo_list_handle: u32, pub num_chunks: u32, pub flags: u32, pub chunks: u64 }
pub const CS_UNION_SIZE: usize = 24;
#[repr(C)] #[derive(Clone, Copy, Default)]
pub struct CsChunkIb { pub pad: u32, pub flags: u32, pub va_start: u64, pub ib_bytes: u32, pub ip_type: u32, pub ip_instance: u32, pub ring: u32 }
#[repr(C)] #[derive(Clone, Copy, Default)]
pub struct CsChunkDep { pub ip_type: u32, pub ip_instance: u32, pub ring: u32, pub ctx_id: u32, pub handle: u64 }
#[repr(C)] #[derive(Clone, Copy, Default)]
pub struct CsChunkFence { pub handle: u32, pub offset: u32 }
#[repr(C)] #[derive(Clone, Copy, Default)]
pub struct CsChunkSem { pub handle: u32 }
#[repr(C)] #[derive(Clone, Copy, Default)]
pub struct CsChunkSyncobj { pub handle: u32, pub flags: u32, pub point: u64 }
#[repr(C)] #[derive(Clone, Copy, Default)]
pub struct CsChunkCpGfxShadow { pub shadow_va: u64, pub csa_va: u64, pub gds_va: u64, pub flags: u64 }

pub const AMDGPU_FENCE_TO_HANDLE_GET_SYNCOBJ: u32 = 0;
pub const AMDGPU_FENCE_TO_HANDLE_GET_SYNCOBJ_FD: u32 = 1;
pub const AMDGPU_FENCE_TO_HANDLE_GET_SYNC_FILE_FD: u32 = 2;
#[repr(C)] #[derive(Clone, Copy, Default)]
pub struct FenceToHandleIn { pub fence: Fence, pub what: u32, pub pad: u32 }
pub const FENCE_TO_HANDLE_UNION_SIZE: usize = 32;

pub const AMDGPU_VM_OP_RESERVE_VMID: u32 = 1;
pub const AMDGPU_VM_OP_UNRESERVE_VMID: u32 = 2;
pub const VM_UNION_SIZE: usize = 8;
#[repr(C)] #[derive(Clone, Copy, Default)]
pub struct SchedIn { pub op: u32, pub fd: u32, pub priority: i32, pub ctx_id: u32 }

#[repr(C)] #[derive(Clone, Copy, Default)]
pub struct GemUserptr { pub addr: u64, pub size: u64, pub flags: u32, pub handle: u32 }

pub const AMDGPU_IDS_FLAGS_FUSION: u64 = 0x1;
pub const AMDGPU_IDS_FLAGS_PREEMPTION: u64 = 0x2;
pub const AMDGPU_IDS_FLAGS_TMZ: u64 = 0x4;

pub const AMDGPU_INFO_ACCEL_WORKING: u32 = 0x00;
pub const AMDGPU_INFO_CRTC_FROM_ID: u32 = 0x01;
pub const AMDGPU_INFO_HW_IP_INFO: u32 = 0x02;
pub const AMDGPU_INFO_HW_IP_COUNT: u32 = 0x03;
pub const AMDGPU_INFO_TIMESTAMP: u32 = 0x05;
pub const AMDGPU_INFO_FW_VERSION: u32 = 0x0e;
pub const AMDGPU_INFO_NUM_BYTES_MOVED: u32 = 0x0f;
pub const AMDGPU_INFO_VRAM_USAGE: u32 = 0x10;
pub const AMDGPU_INFO_GTT_USAGE: u32 = 0x11;
pub const AMDGPU_INFO_GDS_CONFIG: u32 = 0x13;
pub const AMDGPU_INFO_VRAM_GTT: u32 = 0x14;
pub const AMDGPU_INFO_READ_MMR_REG: u32 = 0x15;
pub const AMDGPU_INFO_DEV_INFO: u32 = 0x16;
pub const AMDGPU_INFO_VIS_VRAM_USAGE: u32 = 0x17;
pub const AMDGPU_INFO_NUM_EVICTIONS: u32 = 0x18;
pub const AMDGPU_INFO_MEMORY: u32 = 0x19;
pub const AMDGPU_INFO_VCE_CLOCK_TABLE: u32 = 0x1a;
pub const AMDGPU_INFO_VBIOS: u32 = 0x1b;
pub const AMDGPU_INFO_VBIOS_SIZE: u32 = 0x1;
pub const AMDGPU_INFO_VBIOS_IMAGE: u32 = 0x2;
pub const AMDGPU_INFO_VBIOS_INFO: u32 = 0x3;
pub const AMDGPU_INFO_NUM_HANDLES: u32 = 0x1c;
pub const AMDGPU_INFO_SENSOR: u32 = 0x1d;
pub const AMDGPU_INFO_NUM_VRAM_CPU_PAGE_FAULTS: u32 = 0x1e;
pub const AMDGPU_INFO_VRAM_LOST_COUNTER: u32 = 0x1f;
pub const AMDGPU_INFO_RAS_ENABLED_FEATURES: u32 = 0x20;
pub const AMDGPU_INFO_VIDEO_CAPS: u32 = 0x21;
pub const AMDGPU_INFO_MAX_IBS: u32 = 0x22;
pub const AMDGPU_INFO_GPUVM_FAULT: u32 = 0x23;
pub const AMDGPU_INFO_UQ_FW_AREAS: u32 = 0x24;

/// `struct drm_amdgpu_info` (32 bytes): the 16-byte union is kept as four dwords.
#[repr(C)] #[derive(Clone, Copy, Default)]
pub struct Info { pub return_pointer: u64, pub return_size: u32, pub query: u32, pub u: [u32; 4] }

#[repr(C)] #[derive(Clone, Copy, Default)]
pub struct VramGtt { pub vram_size: u64, pub vram_cpu_accessible_size: u64, pub gtt_size: u64 }
#[repr(C)] #[derive(Clone, Copy, Default)]
pub struct HeapInfo { pub total_heap_size: u64, pub usable_heap_size: u64, pub heap_usage: u64, pub max_allocation: u64 }
#[repr(C)] #[derive(Clone, Copy, Default)]
pub struct MemoryInfo { pub vram: HeapInfo, pub cpu_accessible_vram: HeapInfo, pub gtt: HeapInfo }
#[repr(C)] #[derive(Clone, Copy, Default)]
pub struct Gds {
    pub gds_gfx_partition_size: u32, pub compute_partition_size: u32, pub gds_total_size: u32, pub gws_per_gfx_partition: u32,
    pub gws_per_compute_partition: u32, pub oa_per_gfx_partition: u32, pub oa_per_compute_partition: u32, pub _pad: u32,
}
#[repr(C)] #[derive(Clone, Copy, Default)]
pub struct Firmware { pub ver: u32, pub feature: u32 }
#[repr(C)] #[derive(Clone, Copy)]
pub struct Vbios { pub name: [u8; 64], pub vbios_pn: [u8; 64], pub version: u32, pub pad: u32, pub vbios_ver_str: [u8; 32], pub date: [u8; 32] }
#[repr(C)] #[derive(Clone, Copy, Default)]
pub struct HwIp {
    pub hw_ip_version_major: u32, pub hw_ip_version_minor: u32, pub capabilities_flags: u64,
    pub ib_start_alignment: u32, pub ib_size_alignment: u32, pub available_rings: u32, pub ip_discovery_version: u32,
}
#[repr(C)] #[derive(Clone, Copy, Default)]
pub struct VideoCodecInfo { pub valid: u32, pub max_width: u32, pub max_height: u32, pub max_pixels_per_frame: u32, pub max_level: u32, pub pad: u32 }
#[repr(C)] #[derive(Clone, Copy, Default)]
pub struct VideoCaps { pub codec_info: [VideoCodecInfo; 8] }
#[repr(C)] #[derive(Clone, Copy, Default)]
pub struct GpuvmFault { pub addr: u64, pub status: u32, pub vmhub: u32 }
#[repr(C)] #[derive(Clone, Copy, Default)]
pub struct NumHandles { pub uvd_max_handles: u32, pub uvd_used_handles: u32 }

/// `struct drm_amdgpu_info_device` (448 bytes), see `table::DEV_INFO`.
#[repr(C)] #[derive(Clone, Copy, Default)]
pub struct DevInfo {
    pub device_id: u32,
    pub chip_rev: u32,
    pub external_rev: u32,
    pub pci_rev: u32,
    pub family: u32,
    pub num_shader_engines: u32,
    pub num_shader_arrays_per_engine: u32,
    pub gpu_counter_freq: u32,
    pub max_engine_clock: u64,
    pub max_memory_clock: u64,
    pub cu_active_number: u32,
    pub cu_ao_mask: u32,
    pub cu_bitmap: [[u32; 4]; 4],
    pub enabled_rb_pipes_mask: u32,
    pub num_rb_pipes: u32,
    pub num_hw_gfx_contexts: u32,
    pub pcie_gen: u32,
    pub ids_flags: u64,
    pub virtual_address_offset: u64,
    pub virtual_address_max: u64,
    pub virtual_address_alignment: u32,
    pub pte_fragment_size: u32,
    pub gart_page_size: u32,
    pub ce_ram_size: u32,
    pub vram_type: u32,
    pub vram_bit_width: u32,
    pub vce_harvest_config: u32,
    pub gc_double_offchip_lds_buf: u32,
    pub prim_buf_gpu_addr: u64,
    pub pos_buf_gpu_addr: u64,
    pub cntl_sb_buf_gpu_addr: u64,
    pub param_buf_gpu_addr: u64,
    pub prim_buf_size: u32,
    pub pos_buf_size: u32,
    pub cntl_sb_buf_size: u32,
    pub param_buf_size: u32,
    pub wave_front_size: u32,
    pub num_shader_visible_vgprs: u32,
    pub num_cu_per_sh: u32,
    pub num_tcc_blocks: u32,
    pub gs_vgt_table_depth: u32,
    pub gs_prim_buffer_depth: u32,
    pub max_gs_waves_per_vgt: u32,
    pub pcie_num_lanes: u32,
    pub cu_ao_bitmap: [[u32; 4]; 4],
    pub high_va_offset: u64,
    pub high_va_max: u64,
    pub pa_sc_tile_steering_override: u32,
    pub tcc_disabled_mask: u64,
    pub min_engine_clock: u64,
    pub min_memory_clock: u64,
    pub tcp_cache_size: u32,
    pub num_sqc_per_wgp: u32,
    pub sqc_data_cache_size: u32,
    pub sqc_inst_cache_size: u32,
    pub gl1c_cache_size: u32,
    pub gl2c_cache_size: u32,
    pub mall_size: u64,
    pub enabled_rb_pipes_mask_hi: u32,
    pub shadow_size: u32,
    pub shadow_alignment: u32,
    pub csa_size: u32,
    pub csa_alignment: u32,
    pub userq_ip_mask: u32,
    pub pad: u32,
}

/// Plain bytes of a `#[repr(C)]` value (all of these are integer-only, no padding is
/// read by userspace beyond what the C struct has: the padding of `DevInfo` is zero).
pub fn as_bytes<T: Copy>(v: &T) -> &[u8] {
    unsafe { core::slice::from_raw_parts(v as *const T as *const u8, core::mem::size_of::<T>()) }
}
