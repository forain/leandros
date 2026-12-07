#!/usr/bin/env python3
"""Regenerates golden/abi.txt (sizeof/offsetof/ioctl numbers from the real amdgpu_drm.h) and
tests/abi.rs (the Rust side of the comparison). Needs libdrm headers (/usr/include/libdrm):
  python3 golden/gen.py   (from drivers/amdgpu-tests)"""
import re, subprocess, tempfile, os, sys
S = [  # (C type, Rust type, fields)
 ("struct drm_amdgpu_gem_create_in", "GemCreateIn", ["bo_size","alignment","domains","domain_flags"]),
 ("struct drm_amdgpu_bo_list_in", "BoListIn", ["operation","list_handle","bo_number","bo_info_size","bo_info_ptr"]),
 ("struct drm_amdgpu_bo_list_entry", "BoListEntry", ["bo_handle","bo_priority"]),
 ("struct drm_amdgpu_ctx_in", "CtxIn", ["op","flags","ctx_id","priority"]),
 ("struct drm_amdgpu_gem_mmap_in", "GemMmapIn", ["handle"]),
 ("struct drm_amdgpu_gem_wait_idle_in", "GemWaitIdleIn", ["handle","flags","timeout"]),
 ("struct drm_amdgpu_gem_metadata", "GemMetadata", ["handle","op","data"]),
 ("struct drm_amdgpu_wait_cs_in", "WaitCsIn", ["handle","timeout","ip_type","ip_instance","ring","ctx_id"]),
 ("struct drm_amdgpu_fence", "Fence", ["ctx_id","ip_type","ip_instance","ring","seq_no"]),
 ("struct drm_amdgpu_wait_fences_in", "WaitFencesIn", ["fences","fence_count","wait_all","timeout_ns"]),
 ("struct drm_amdgpu_gem_op", "GemOp", ["handle","op","value"]),
 ("struct drm_amdgpu_gem_va", "GemVa", ["handle","operation","flags","va_address","offset_in_bo","map_size","vm_timeline_point","vm_timeline_syncobj_out","num_syncobj_handles","input_fence_syncobj_handles"]),
 ("struct drm_amdgpu_cs_chunk", "CsChunk", ["chunk_id","length_dw","chunk_data"]),
 ("struct drm_amdgpu_cs_in", "CsIn", ["ctx_id","bo_list_handle","num_chunks","flags","chunks"]),
 ("struct drm_amdgpu_cs_chunk_ib", "CsChunkIb", ["flags","va_start","ib_bytes","ip_type","ip_instance","ring"]),
 ("struct drm_amdgpu_cs_chunk_dep", "CsChunkDep", ["ip_type","ip_instance","ring","ctx_id","handle"]),
 ("struct drm_amdgpu_cs_chunk_fence", "CsChunkFence", ["handle","offset"]),
 ("struct drm_amdgpu_cs_chunk_sem", "CsChunkSem", ["handle"]),
 ("struct drm_amdgpu_cs_chunk_syncobj", "CsChunkSyncobj", ["handle","flags","point"]),
 ("struct drm_amdgpu_cs_chunk_cp_gfx_shadow", "CsChunkCpGfxShadow", ["shadow_va","csa_va","gds_va","flags"]),
 ("struct drm_amdgpu_sched_in", "SchedIn", ["op","fd","priority","ctx_id"]),
 ("struct drm_amdgpu_gem_userptr", "GemUserptr", ["addr","size","flags","handle"]),
 ("struct drm_amdgpu_info", "Info", ["return_pointer","return_size","query"]),
 ("struct drm_amdgpu_info_vram_gtt", "VramGtt", ["vram_size","vram_cpu_accessible_size","gtt_size"]),
 ("struct drm_amdgpu_heap_info", "HeapInfo", ["total_heap_size","usable_heap_size","heap_usage","max_allocation"]),
 ("struct drm_amdgpu_memory_info", "MemoryInfo", ["vram","cpu_accessible_vram","gtt"]),
 ("struct drm_amdgpu_info_gds", "Gds", ["gds_gfx_partition_size","compute_partition_size","gds_total_size","gws_per_gfx_partition","gws_per_compute_partition","oa_per_gfx_partition","oa_per_compute_partition"]),
 ("struct drm_amdgpu_info_firmware", "Firmware", ["ver","feature"]),
 ("struct drm_amdgpu_info_vbios", "Vbios", ["name","vbios_pn","version","vbios_ver_str","date"]),
 ("struct drm_amdgpu_info_hw_ip", "HwIp", ["hw_ip_version_major","hw_ip_version_minor","capabilities_flags","ib_start_alignment","ib_size_alignment","available_rings","ip_discovery_version"]),
 ("struct drm_amdgpu_info_video_codec_info", "VideoCodecInfo", ["valid","max_width","max_height","max_pixels_per_frame","max_level"]),
 ("struct drm_amdgpu_info_video_caps", "VideoCaps", ["codec_info"]),
 ("struct drm_amdgpu_info_gpuvm_fault", "GpuvmFault", ["addr","status","vmhub"]),
 ("struct drm_amdgpu_info_num_handles", "NumHandles", ["uvd_max_handles","uvd_used_handles"]),
 ("struct drm_amdgpu_info_device", "DevInfo", None),  # fields parsed from abi.rs
 # unions: size only
 ("union drm_amdgpu_gem_create", None, []), ("union drm_amdgpu_gem_mmap", None, []), ("union drm_amdgpu_ctx", None, []),
 ("union drm_amdgpu_bo_list", None, []), ("union drm_amdgpu_cs", None, []), ("union drm_amdgpu_gem_wait_idle", None, []),
 ("union drm_amdgpu_wait_cs", None, []), ("union drm_amdgpu_wait_fences", None, []), ("union drm_amdgpu_vm", None, []),
 ("union drm_amdgpu_fence_to_handle", None, []), ("union drm_amdgpu_sched", None, []),
]
IOCTLS = ["GEM_CREATE","GEM_MMAP","CTX","BO_LIST","CS","INFO","GEM_METADATA","GEM_WAIT_IDLE","GEM_VA","WAIT_CS","GEM_OP","GEM_USERPTR","WAIT_FENCES","VM","FENCE_TO_HANDLE","SCHED"]
here = os.path.dirname(os.path.abspath(__file__)); root = os.path.dirname(here)
abi = open(os.path.join(root, "../src/amdgpu/abi.rs")).read()
m = re.search(r"pub struct DevInfo \{(.*?)\n\}", abi, re.S)
devf = re.findall(r"pub (\w+):", m.group(1))
c = ['#include <stdio.h>', '#include <stddef.h>', '#include <stdint.h>', '#include <drm.h>', '#include <amdgpu_drm.h>', 'int main(void){']
for ct, rt, fs in S:
    tag = ct.split()[-1]
    c.append(f'printf("size {tag} %zu\\n", sizeof({ct}));')
    for f in (devf if fs is None else fs):
        c.append(f'printf("off {tag}.{f} %zu\\n", offsetof({ct}, {f}));')
for n in IOCTLS: c.append(f'printf("ioctl {n} 0x%08lx\\n", (unsigned long)DRM_IOCTL_AMDGPU_{n});')
c.append('printf("const DRM_COMMAND_BASE 0x%x\\n", DRM_COMMAND_BASE); return 0; }')
with tempfile.TemporaryDirectory() as d:
    open(d + "/g.c", "w").write("\n".join(c))
    subprocess.check_call(["gcc", "-I/usr/include/libdrm", "-o", d + "/g", d + "/g.c"])
    out = subprocess.check_output([d + "/g"]).decode()
hdr = "# sizeof/offsetof/ioctl numbers from /usr/include/libdrm/amdgpu_drm.h (libdrm 2.4.134), x86_64 gcc. Regenerate: python3 golden/gen.py\n"
open(os.path.join(here, "abi.txt"), "w").write(hdr + out)
r = ['// Generated by golden/gen.py. Compares abi.rs against golden/abi.txt (the C header, byte-exact).', 'use amdgpu_tests::abi::*;', 'use core::mem::{offset_of, size_of};', '',
     'fn golden() -> std::collections::BTreeMap<String, u64> {',
     '    let t = include_str!("../golden/abi.txt");',
     '    let mut m = std::collections::BTreeMap::new();',
     '    for l in t.lines().filter(|l| !l.starts_with(\'#\')) {',
     '        let p: Vec<&str> = l.split_whitespace().collect();',
     '        let v = if let Some(h) = p[2].strip_prefix("0x") { u64::from_str_radix(h, 16).unwrap() } else { p[2].parse().unwrap() };',
     '        m.insert(format!("{} {}", p[0], p[1]), v);',
     '    }',
     '    m',
     '}', '']
r.append('#[test]\nfn struct_sizes_and_offsets_match_the_c_header() {\n    let g = golden();\n    let mut bad = Vec::new();')
for ct, rt, fs in S:
    if rt is None: continue
    tag = ct.split()[-1]
    r.append(f'    if g["size {tag}"] != size_of::<{rt}>() as u64 {{ bad.push(format!("size {tag}: C {{}} Rust {{}}", g["size {tag}"], size_of::<{rt}>())); }}')
    for f in (devf if fs is None else fs):
        r.append(f'    if g["off {tag}.{f}"] != offset_of!({rt}, {f}) as u64 {{ bad.push(format!("off {tag}.{f}: C {{}} Rust {{}}", g["off {tag}.{f}"], offset_of!({rt}, {f}))); }}')
r.append('    assert!(bad.is_empty(), "layout mismatches:\\n{}", bad.join("\\n"));\n}\n')
r.append('#[test]\nfn union_sizes_match_the_c_header() {\n    let g = golden();')
un = {"gem_create":"GEM_CREATE_UNION_SIZE","gem_mmap":"GEM_MMAP_UNION_SIZE","ctx":"CTX_UNION_SIZE","bo_list":"BO_LIST_UNION_SIZE","cs":"CS_UNION_SIZE","gem_wait_idle":"GEM_WAIT_IDLE_UNION_SIZE","wait_cs":"WAIT_CS_UNION_SIZE","wait_fences":"WAIT_FENCES_UNION_SIZE","vm":"VM_UNION_SIZE","fence_to_handle":"FENCE_TO_HANDLE_UNION_SIZE"}
for k, v in un.items(): r.append(f'    assert_eq!(g["size drm_amdgpu_{k}"], {v} as u64, "{k}");')
r.append('    assert_eq!(g["size drm_amdgpu_sched"], size_of::<SchedIn>() as u64);\n}\n')
r.append('#[test]\nfn ioctl_numbers_match_the_c_header() {\n    let g = golden();\n    assert_eq!(g["const DRM_COMMAND_BASE"], DRM_COMMAND_BASE as u64);')
dirs = {"GEM_CREATE":("IOWR","GEM_CREATE_UNION_SIZE"),"GEM_MMAP":("IOWR","GEM_MMAP_UNION_SIZE"),"CTX":("IOWR","CTX_UNION_SIZE"),"BO_LIST":("IOWR","BO_LIST_UNION_SIZE"),"CS":("IOWR","CS_UNION_SIZE"),"INFO":("IOW","size_of::<Info>()"),"GEM_METADATA":("IOWR","size_of::<GemMetadata>()"),"GEM_WAIT_IDLE":("IOWR","GEM_WAIT_IDLE_UNION_SIZE"),"GEM_VA":("IOW","size_of::<GemVa>()"),"WAIT_CS":("IOWR","WAIT_CS_UNION_SIZE"),"GEM_OP":("IOWR","size_of::<GemOp>()"),"GEM_USERPTR":("IOWR","size_of::<GemUserptr>()"),"WAIT_FENCES":("IOWR","WAIT_FENCES_UNION_SIZE"),"VM":("IOWR","VM_UNION_SIZE"),"FENCE_TO_HANDLE":("IOWR","FENCE_TO_HANDLE_UNION_SIZE"),"SCHED":("IOW","size_of::<SchedIn>()")}
for n in IOCTLS:
    d, sz = dirs[n]
    dr = "IOC_WRITE" if d == "IOW" else "IOC_READ | IOC_WRITE"
    r.append(f'    assert_eq!(g["ioctl {n}"], drm_ioc({dr}, DRM_COMMAND_BASE + NR_{n}, ({sz}) as u32) as u64, "{n}");')
r.append('}\n')
open(os.path.join(root, "tests/abi.rs"), "w").write("\n".join(r))
