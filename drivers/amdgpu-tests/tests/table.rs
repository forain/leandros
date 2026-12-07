//! The captured table is internally consistent and says what the GPU told us.
use amdgpu_tests::{abi::*, table::*};
use core::mem::size_of;

#[test]
fn dev_info_identity() {
    assert_eq!(size_of::<DevInfo>(), 448);
    assert_eq!(DEV_INFO.device_id, 0x164e);
    assert_eq!(DEV_INFO.pci_rev, 0xc1);
    assert_eq!(DEV_INFO.family, 149); // AMDGPU_FAMILY_GC_10_3_6
    assert_eq!((DEV_INFO.num_shader_engines, DEV_INFO.num_shader_arrays_per_engine), (1, 1));
    assert_eq!(DEV_INFO.cu_active_number, DEV_INFO.cu_bitmap[0][0].count_ones());
    assert_eq!(DEV_INFO.wave_front_size, 32); // RDNA2 wave32 default
    assert!(DEV_INFO.virtual_address_offset >= 0x1_0000);
    assert!(DEV_INFO.virtual_address_offset < DEV_INFO.virtual_address_max);
    assert!(DEV_INFO.high_va_offset < DEV_INFO.high_va_max);
}

#[test]
fn heaps_are_consistent() {
    assert_eq!(VRAM_GTT.vram_size, MEM_VRAM_USABLE); // VRAM_GTT reports the usable size
    assert_eq!(VRAM_GTT.gtt_size, MEM_GTT_USABLE);
    assert!(MEM_VRAM_USABLE <= MEM_VRAM_TOTAL && MEM_GTT_USABLE <= MEM_GTT_TOTAL);
}

#[test]
fn hw_ips_match_the_discovery() {
    // GFX, COMPUTE, SDMA, VCN dec/enc, JPEG present; UVD, VCE, UVD_ENC, VPE absent.
    for t in [0usize, 1, 2, 6, 7, 8] { assert_eq!(HW_IP_COUNT[t], 1, "ip {t}"); assert_ne!(HW_IP_INFO[t].available_rings, 0); }
    for t in [3usize, 4, 5, 9] { assert_eq!(HW_IP_COUNT[t], -1); assert_eq!(HW_IP_INFO[t].available_rings, 0); }
    assert_eq!((HW_IP_INFO[0].hw_ip_version_major, HW_IP_INFO[0].hw_ip_version_minor), (10, 0)); // the kernel's gfx ip block version for GC 10.3
    assert_eq!(HW_IP_INFO[0].ib_start_alignment, 32);
}

#[test]
fn firmware_and_registers() {
    let fw = |t, i| FW_VERSION.iter().find(|e| e.0 == t && e.1 == i).map(|e| e.2);
    assert_eq!(fw(4, 0), Some(0xe)); // GFX_ME
    assert_eq!(fw(10, 0), Some(0x544fdd)); // SMC
    assert_eq!(fw(14, 0), Some(0x4121022)); // VCN
    assert_eq!(fw(3, 99), None);
    assert_eq!(MMR.iter().find(|e| e.0 == 0x263e).unwrap().1, 0x42); // GB_ADDR_CONFIG
    assert!(MMR.iter().all(|e| e.0 != 0x1285)); // free-running counter is not served
}

#[test]
fn video_caps_cover_the_vaapi_set() {
    // Codec order MPEG2, MPEG4, VC1, MPEG4_AVC, HEVC, JPEG, VP9, AV1; valid is element 0.
    let v = VIDEO_CAPS_DECODE;
    assert_eq!(v[3][0], 1); // H.264 decode
    assert_eq!(v[4][0], 1); // HEVC decode
    assert_eq!(v[7][0], 1); // AV1 decode
    assert!(v[3][1] >= 4096);
}
