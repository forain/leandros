//! Values captured from the real GPU (Ryzen 9 7950X "Raphael" iGPU, 1002:164e rev c1,
//! GC 10.3.6) on the Linux desktop, read-only, 2026-12-06: a libdrm_amdgpu 2.4.134 program
//! (`amdgpu_device_initialize`, `amdgpu_query_info`, `drmCommandWrite(DRM_AMDGPU_INFO)`)
//! run as the user on renderD128 of card1 under Linux 7.3.6 (amdgpu 3.64.0). They are
//! plain numbers, no firmware and no VBIOS image. The fake backend (`amdgpu.fake=1`)
//! answers AMDGPU_INFO from them; the bare-metal driver replaces them with what its
//! own bring-up reads. Each item names the AMDGPU_INFO query it came from.
use super::abi::*;

/// AMDGPU_INFO_DEV_INFO (query 0x16), 448 bytes (`struct drm_amdgpu_info_device`).
pub const DEV_INFO: DevInfo = DevInfo {
    device_id: 0x164e,
    chip_rev: 0x1,
    external_rev: 0x2,
    pci_rev: 0xc1,
    family: 0x95,
    num_shader_engines: 0x1,
    num_shader_arrays_per_engine: 0x1,
    gpu_counter_freq: 0x186a0,
    max_engine_clock: 0x2191c0,
    max_memory_clock: 0x1b7740,
    cu_active_number: 0x2,
    cu_ao_mask: 0x3,
    cu_bitmap: [[0x3, 0x0, 0x0, 0x0], [0x0, 0x0, 0x0, 0x0], [0x0, 0x0, 0x0, 0x0], [0x0, 0x0, 0x0, 0x0]],
    enabled_rb_pipes_mask: 0x1,
    num_rb_pipes: 0x1,
    num_hw_gfx_contexts: 0x8,
    pcie_gen: 0x4,
    ids_flags: 0x11,
    virtual_address_offset: 0x10000,
    virtual_address_max: 0x800000000000,
    virtual_address_alignment: 0x1000,
    pte_fragment_size: 0x200000,
    gart_page_size: 0x1000,
    ce_ram_size: 0x10000,
    vram_type: 0xa,
    vram_bit_width: 0x80,
    vce_harvest_config: 0x0,
    gc_double_offchip_lds_buf: 0x1,
    prim_buf_gpu_addr: 0x0,
    pos_buf_gpu_addr: 0x0,
    cntl_sb_buf_gpu_addr: 0x0,
    param_buf_gpu_addr: 0x0,
    prim_buf_size: 0x0,
    pos_buf_size: 0x0,
    cntl_sb_buf_size: 0x0,
    param_buf_size: 0x0,
    wave_front_size: 0x20,
    num_shader_visible_vgprs: 0x400,
    num_cu_per_sh: 0x2,
    num_tcc_blocks: 0x2,
    gs_vgt_table_depth: 0x20,
    gs_prim_buffer_depth: 0x700,
    max_gs_waves_per_vgt: 0x20,
    pcie_num_lanes: 0x10,
    cu_ao_bitmap: [[0x3, 0x0, 0x0, 0x0], [0x0, 0x0, 0x0, 0x0], [0x0, 0x0, 0x0, 0x0], [0x0, 0x0, 0x0, 0x0]],
    high_va_offset: 0xffff800000000000,
    high_va_max: 0xffffffffffbf0000,
    pa_sc_tile_steering_override: 0x0,
    tcc_disabled_mask: 0x0,
    min_engine_clock: 0x61a80,
    min_memory_clock: 0x1b7740,
    tcp_cache_size: 0x0,
    num_sqc_per_wgp: 0x0,
    sqc_data_cache_size: 0x0,
    sqc_inst_cache_size: 0x0,
    gl1c_cache_size: 0x0,
    gl2c_cache_size: 0x0,
    mall_size: 0x0,
    enabled_rb_pipes_mask_hi: 0x0,
    shadow_size: 0x0,
    shadow_alignment: 0x0,
    csa_size: 0x0,
    csa_alignment: 0x0,
    userq_ip_mask: 0x0,
    pad: 0x0,
};

/// AMDGPU_INFO_MEMORY (0x19): the heap totals; usage is live (`heap_usage` is filled by the caller).
pub const MEM_VRAM_TOTAL: u64 = 0x20000000;
pub const MEM_VRAM_USABLE: u64 = 0x1e7e8000;
pub const MEM_VRAM_MAX_ALLOC: u64 = 0x16dee000;
pub const MEM_VIS_TOTAL: u64 = 0x20000000;
pub const MEM_VIS_USABLE: u64 = 0x1e7e8000;
pub const MEM_VIS_MAX_ALLOC: u64 = 0x16dee000;
pub const MEM_GTT_TOTAL: u64 = 0xbadb58000;
pub const MEM_GTT_USABLE: u64 = 0xba8f7b000;
pub const MEM_GTT_MAX_ALLOC: u64 = 0x8beb9c400;
/// AMDGPU_INFO_VRAM_GTT (0x14): vram_size, vram_cpu_accessible_size, gtt_size.
pub const VRAM_GTT: VramGtt = VramGtt { vram_size: 0x1e7e8000, vram_cpu_accessible_size: 0x1e7e8000, gtt_size: 0xba8f7b000 };
/// AMDGPU_INFO_GDS_CONFIG (0x13).
pub const GDS: Gds = Gds { gds_gfx_partition_size: 0x0, compute_partition_size: 0x10000, gds_total_size: 0x10000, gws_per_gfx_partition: 0x0, gws_per_compute_partition: 0x40, oa_per_gfx_partition: 0x0, oa_per_compute_partition: 0x10, _pad: 0x0 };
/// AMDGPU_INFO_HW_IP_INFO (0x02) per AMDGPU_HW_IP_* type 0..9 (instance 0). Type 3, 4, 5 and 9 (UVD, VCE, UVD_ENC, VPE) are absent: the kernel answers a zeroed struct for INFO and EINVAL for HW_IP_COUNT.
pub const HW_IP_INFO: [HwIp; 10] = [
    HwIp { hw_ip_version_major: 10, hw_ip_version_minor: 0, capabilities_flags: 0x0, ib_start_alignment: 0x20, ib_size_alignment: 0x20, available_rings: 0x1, ip_discovery_version: 0xa0306 },
    HwIp { hw_ip_version_major: 10, hw_ip_version_minor: 0, capabilities_flags: 0x0, ib_start_alignment: 0x20, ib_size_alignment: 0x20, available_rings: 0xf, ip_discovery_version: 0xa0306 },
    HwIp { hw_ip_version_major: 5, hw_ip_version_minor: 2, capabilities_flags: 0x0, ib_start_alignment: 0x100, ib_size_alignment: 0x4, available_rings: 0x1, ip_discovery_version: 0x50206 },
    HwIp { hw_ip_version_major: 0, hw_ip_version_minor: 0, capabilities_flags: 0x0, ib_start_alignment: 0x0, ib_size_alignment: 0x0, available_rings: 0x0, ip_discovery_version: 0x0 },
    HwIp { hw_ip_version_major: 0, hw_ip_version_minor: 0, capabilities_flags: 0x0, ib_start_alignment: 0x0, ib_size_alignment: 0x0, available_rings: 0x0, ip_discovery_version: 0x0 },
    HwIp { hw_ip_version_major: 0, hw_ip_version_minor: 0, capabilities_flags: 0x0, ib_start_alignment: 0x0, ib_size_alignment: 0x0, available_rings: 0x0, ip_discovery_version: 0x0 },
    HwIp { hw_ip_version_major: 3, hw_ip_version_minor: 0, capabilities_flags: 0x0, ib_start_alignment: 0x100, ib_size_alignment: 0x40, available_rings: 0x1, ip_discovery_version: 0x30102 },
    HwIp { hw_ip_version_major: 3, hw_ip_version_minor: 0, capabilities_flags: 0x0, ib_start_alignment: 0x100, ib_size_alignment: 0x4, available_rings: 0x1, ip_discovery_version: 0x30102 },
    HwIp { hw_ip_version_major: 3, hw_ip_version_minor: 0, capabilities_flags: 0x0, ib_start_alignment: 0x100, ib_size_alignment: 0x40, available_rings: 0x1, ip_discovery_version: 0x30102 },
    HwIp { hw_ip_version_major: 0, hw_ip_version_minor: 0, capabilities_flags: 0x0, ib_start_alignment: 0x0, ib_size_alignment: 0x0, available_rings: 0x0, ip_discovery_version: 0x0 },
];
/// AMDGPU_INFO_HW_IP_COUNT (0x03) per type (instance count); -1 = EINVAL.
pub const HW_IP_COUNT: [i32; 10] = [1, 1, 1, -1, -1, -1, 1, 1, 1, -1];
/// AMDGPU_INFO_FW_VERSION (0x0e): (fw_type, index, ver, feature); anything not listed is EINVAL (the kernel ignores `ip_instance`).
pub const FW_VERSION: &[(u32, u32, u32, u32)] = &[
    (1, 0, 0x0, 0),
    (1, 1, 0x0, 0),
    (1, 2, 0x0, 0),
    (1, 3, 0x0, 0),
    (2, 0, 0x0, 0),
    (2, 1, 0x0, 0),
    (2, 2, 0x0, 0),
    (2, 3, 0x0, 0),
    (3, 0, 0x0, 0),
    (3, 1, 0x0, 0),
    (3, 2, 0x0, 0),
    (3, 3, 0x0, 0),
    (4, 0, 0xe, 38),
    (4, 1, 0xe, 38),
    (4, 2, 0xe, 38),
    (4, 3, 0xe, 38),
    (5, 0, 0x12, 38),
    (5, 1, 0x12, 38),
    (5, 2, 0x12, 38),
    (5, 3, 0x12, 38),
    (6, 0, 0x3, 38),
    (6, 1, 0x3, 38),
    (6, 2, 0x3, 38),
    (6, 3, 0x3, 38),
    (7, 0, 0x1f, 1),
    (7, 1, 0x1f, 1),
    (7, 2, 0x1f, 1),
    (7, 3, 0x1f, 1),
    (8, 0, 0x1c, 38),
    (8, 1, 0x1c, 38),
    (10, 0, 0x544fdd, 0),
    (10, 1, 0x544fdd, 0),
    (10, 2, 0x544fdd, 0),
    (10, 3, 0x544fdd, 0),
    (11, 0, 0x9, 52),
    (12, 0, 0x0, 0),
    (12, 1, 0x0, 0),
    (12, 2, 0x0, 0),
    (12, 3, 0x0, 0),
    (13, 0, 0x21000119, 553648409),
    (13, 1, 0x21000119, 553648409),
    (13, 2, 0x21000119, 553648409),
    (13, 3, 0x21000119, 553648409),
    (14, 0, 0x4121022, 0),
    (14, 1, 0x4121022, 0),
    (14, 2, 0x4121022, 0),
    (14, 3, 0x4121022, 0),
    (15, 0, 0x1, 1),
    (15, 1, 0x1, 1),
    (15, 2, 0x1, 1),
    (15, 3, 0x1, 1),
    (16, 0, 0x1, 1),
    (16, 1, 0x1, 1),
    (16, 2, 0x1, 1),
    (16, 3, 0x1, 1),
    (17, 0, 0x1, 1),
    (17, 1, 0x1, 1),
    (17, 2, 0x1, 1),
    (17, 3, 0x1, 1),
    (18, 0, 0x0, 0),
    (18, 1, 0x0, 0),
    (18, 2, 0x0, 0),
    (18, 3, 0x0, 0),
    (19, 2, 0x0, 0),
    (19, 3, 0x0, 0),
    (20, 0, 0x5003700, 0),
    (20, 1, 0x5003700, 0),
    (20, 2, 0x5003700, 0),
    (20, 3, 0x5003700, 0),
    (21, 0, 0x7, 0),
    (21, 1, 0x7, 0),
    (21, 2, 0x7, 0),
    (21, 3, 0x7, 0),
    (22, 0, 0x0, 0),
    (22, 1, 0x0, 0),
    (22, 2, 0x0, 0),
    (22, 3, 0x0, 0),
    (23, 0, 0x0, 0),
    (23, 1, 0x0, 0),
    (23, 2, 0x0, 0),
    (23, 3, 0x0, 0),
    (24, 0, 0x0, 0),
    (24, 1, 0x0, 0),
    (24, 2, 0x0, 0),
    (24, 3, 0x0, 0),
    (25, 0, 0x0, 0),
    (25, 1, 0x0, 0),
    (25, 2, 0x0, 0),
    (25, 3, 0x0, 0),
    (26, 0, 0x0, 0),
    (26, 1, 0x0, 0),
    (26, 2, 0x0, 0),
    (26, 3, 0x0, 0),
    (27, 0, 0x0, 0),
    (27, 1, 0x0, 0),
    (27, 2, 0x0, 0),
    (27, 3, 0x0, 0),
    (28, 0, 0x0, 0),
    (28, 1, 0x0, 0),
    (28, 2, 0x0, 0),
    (28, 3, 0x0, 0),
];
/// AMDGPU_INFO_VIDEO_CAPS (0x21) type 0 (DECODE); codec order MPEG2, MPEG4, VC1, MPEG4_AVC, HEVC, JPEG, VP9, AV1; entries are valid, max_width, max_height, max_pixels_per_frame, max_level, pad.
pub const VIDEO_CAPS_DECODE: [[u32; 6]; 8] = [[0x0, 0x0, 0x0, 0x0, 0x0, 0x0], [0x0, 0x0, 0x0, 0x0, 0x0, 0x0], [0x0, 0x0, 0x0, 0x0, 0x0, 0x0], [0x1, 0x1000, 0x1000, 0x1000000, 0x34, 0x0], [0x1, 0x2000, 0x1100, 0x2200000, 0xba, 0x0], [0x1, 0x4000, 0x4000, 0x10000000, 0x0, 0x0], [0x1, 0x2000, 0x1100, 0x2200000, 0x0, 0x0], [0x1, 0x2000, 0x1100, 0x2200000, 0x0, 0x0]];
/// AMDGPU_INFO_VIDEO_CAPS (0x21) type 1 (ENCODE); codec order MPEG2, MPEG4, VC1, MPEG4_AVC, HEVC, JPEG, VP9, AV1; entries are valid, max_width, max_height, max_pixels_per_frame, max_level, pad.
pub const VIDEO_CAPS_ENCODE: [[u32; 6]; 8] = [[0x0, 0x0, 0x0, 0x0, 0x0, 0x0], [0x0, 0x0, 0x0, 0x0, 0x0, 0x0], [0x0, 0x0, 0x0, 0x0, 0x0, 0x0], [0x1, 0x1000, 0x1000, 0x1000000, 0x0, 0x0], [0x1, 0x2000, 0x1100, 0x2200000, 0x0, 0x0], [0x0, 0x0, 0x0, 0x0, 0x0, 0x0], [0x0, 0x0, 0x0, 0x0, 0x0, 0x0], [0x0, 0x0, 0x0, 0x0, 0x0, 0x0]];
/// AMDGPU_INFO_READ_MMR_REG (0x15): every dword offset the kernel allowed (probed 0..0x40000 with se/sh = broadcast), value at the capture time (idle; the free-running counter at 0x1285 is left out). 0x263e = GB_ADDR_CONFIG.
pub const MMR: &[(u32, u32)] = &[
    (0x2002, 0x04000008),
    (0x2004, 0x00003028),
    (0x2005, 0x00000006),
    (0x2006, 0x00000006),
    (0x200e, 0x00000006),
    (0x200f, 0x00000006),
    (0x2084, 0x00000000),
    (0x2085, 0x00000000),
    (0x2086, 0x00000000),
    (0x2087, 0xbc004223),
    (0x2088, 0x00000002),
    (0x2089, 0x00000001),
    (0x219c, 0x00000000),
    (0x219d, 0x00000c00),
    (0x219e, 0x00200000),
    (0x21a0, 0x80060000),
    (0x263e, 0x00000042),
];
/// AMDGPU_INFO_SENSOR (0x1d) by type: GFX_SCLK MHz, GFX_MCLK MHz, GPU_TEMP mC, GPU_LOAD %, AVG_POWER W, VDDNB mV, VDDGFX mV, then pstate clocks and INPUT_POWER. Index = type - 1.
pub const SENSORS: [u32; 12] = [2200, 1800, 49000, 5, 7, 945, 1305, 0, 0, 0, 0, 7];
/// AMDGPU_INFO_MAX_IBS (0x22) as (gfx, compute, dma) is one value on this kernel.
pub const MAX_IBS: u32 = 192;
/// AMDGPU_INFO_VBIOS (0x1b) type VBIOS_INFO: identity strings only (the image and its size are not served).
pub const VBIOS_NAME: &str = "Raphael Generic VBIOS";
pub const VBIOS_PN: &str = "102-RAPHAEL-008";
pub const VBIOS_VERSION: u32 = 538116104;
pub const VBIOS_VER_STR: &str = "032.019.000.008.000000";
pub const VBIOS_DATE: &str = "2022/09/26 22:19";
