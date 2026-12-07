// Read-only AMDGPU_INFO probe. Opens renderD128 (no master, unprivileged) and dumps each query
// as <outdir>/<name>.bin plus a decoded line on stdout. Build: gcc -O1 -o info-probe info-probe.c
// (needs /usr/include/libdrm/amdgpu_drm.h only; no libdrm link, raw DRM_IOCTL_AMDGPU_INFO).
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <stdint.h>
#include <fcntl.h>
#include <errno.h>
#include <unistd.h>
#include <sys/ioctl.h>
#include <drm.h>
#include <amdgpu_drm.h>

static int fd; static const char *out;

static int q(const char *name, uint32_t id, uint64_t extra_fn, void *buf, uint32_t size,
             uint32_t a, uint32_t b, uint32_t c, uint32_t d) {
  struct drm_amdgpu_info req; memset(&req, 0, sizeof req);
  memset(buf, 0, size);
  req.return_pointer = (uintptr_t)buf; req.return_size = size; req.query = id;
  switch (id) {
  case AMDGPU_INFO_HW_IP_INFO: case AMDGPU_INFO_HW_IP_COUNT:
    req.query_hw_ip.type = a; req.query_hw_ip.ip_instance = b; break;
  case AMDGPU_INFO_FW_VERSION:
    req.query_fw.fw_type = a; req.query_fw.ip_instance = b; req.query_fw.index = c; break;
  case AMDGPU_INFO_VBIOS:
    req.vbios_info.type = a; req.vbios_info.offset = b; break;
  case AMDGPU_INFO_SENSOR: req.sensor_info.type = a; break;
  case AMDGPU_INFO_VIDEO_CAPS: req.video_cap.type = a; break;
  }
  (void)d; (void)extra_fn;
  int r = ioctl(fd, DRM_IOCTL_AMDGPU_INFO, &req);
  int e = errno;
  printf("%-34s id=0x%02x a=%u b=%u c=%u size=%u -> %s", name, id, a, b, c, size, r ? strerror(e) : "ok");
  if (!r) {
    char p[512]; snprintf(p, sizeof p, "%s/%s.bin", out, name);
    FILE *f = fopen(p, "wb"); if (f) { fwrite(buf, 1, size, f); fclose(f); }
    printf("  [");
    for (uint32_t i = 0; i < size && i < 16; i++) printf("%02x", ((uint8_t *)buf)[i]);
    printf("%s]", size > 16 ? "..." : "");
  }
  printf("\n");
  return r;
}

int main(int argc, char **argv) {
  const char *node = argc > 2 ? argv[2] : "/dev/dri/renderD128";
  out = argc > 1 ? argv[1] : ".";
  fd = open(node, O_RDWR); if (fd < 0) { perror("open"); return 1; }
  static uint8_t buf[1 << 16];
  uint32_t v;
  q("accel_working", AMDGPU_INFO_ACCEL_WORKING, 0, buf, 4, 0, 0, 0, 0);
  q("hw_ip_count_gfx", AMDGPU_INFO_HW_IP_COUNT, 0, buf, 4, 0, 0, 0, 0);
  for (v = 0; v < AMDGPU_HW_IP_NUM; v++) {
    char n[64]; snprintf(n, sizeof n, "hw_ip_count_%u", v);
    q(n, AMDGPU_INFO_HW_IP_COUNT, 0, buf, 4, v, 0, 0, 0);
    snprintf(n, sizeof n, "hw_ip_info_%u", v);
    q(n, AMDGPU_INFO_HW_IP_INFO, 0, buf, sizeof(struct drm_amdgpu_info_hw_ip), v, 0, 0, 0);
  }
  static const struct { const char *n; uint32_t t; } fw[] = {
    {"vce",1},{"uvd",2},{"gmc",3},{"gfx_me",4},{"gfx_pfp",5},{"gfx_ce",6},{"gfx_rlc",7},{"gfx_mec",8},
    {"smc",0xa},{"sdma",0xb},{"sos",0xc},{"asd",0xd},{"vcn",0xe},{"rlc_restore_cntl",0xf},
    {"rlc_restore_gpm",0x10},{"rlc_restore_srm",0x11},{"dmcu",0x12},{"ta",0x13},{"dmcub",0x14},
    {"toc",0x15},{"cap",0x16},{"rlcp",0x17},{"rlcv",0x18},{"mes_kiq",0x19},{"mes",0x1a},{"imu",0x1b},{"vpe",0x1c}};
  for (unsigned i = 0; i < sizeof fw / sizeof *fw; i++) {
    char n[64]; snprintf(n, sizeof n, "fw_version_%s", fw[i].n);
    q(n, AMDGPU_INFO_FW_VERSION, 0, buf, sizeof(struct drm_amdgpu_info_firmware), fw[i].t, 0, 0, 0);
  }
  q("dev_info", AMDGPU_INFO_DEV_INFO, 0, buf, sizeof(struct drm_amdgpu_info_device), 0, 0, 0, 0);
  if (!0) {
    struct drm_amdgpu_info_device *d = (void *)buf; // from last call still intact
#define P(f) printf("  dev_info.%-28s = 0x%llx (%llu)\n", #f, (unsigned long long)d->f, (unsigned long long)d->f)
    P(device_id); P(chip_rev); P(external_rev); P(pci_rev); P(family); P(num_shader_engines);
    P(num_shader_arrays_per_engine); P(gpu_counter_freq); P(max_engine_clock); P(max_memory_clock);
    P(cu_active_number); P(cu_ao_mask); P(cu_bitmap[0][0]); P(enabled_rb_pipes_mask); P(num_rb_pipes);
    P(num_hw_gfx_contexts); P(ids_flags); P(virtual_address_offset); P(virtual_address_max);
    P(virtual_address_alignment); P(pte_fragment_size); P(gart_page_size); P(ce_ram_size);
    P(vram_type); P(vram_bit_width); P(vce_harvest_config); P(gc_double_offchip_lds_buf);
    P(prim_buf_gpu_addr); P(pos_buf_gpu_addr); P(cntl_sb_buf_gpu_addr); P(param_buf_gpu_addr);
    P(prim_buf_size); P(pos_buf_size); P(cntl_sb_buf_size); P(param_buf_size);
    P(wave_front_size); P(num_shader_visible_vgprs); P(num_cu_per_sh); P(num_tcc_blocks);
    P(gs_vgt_table_depth); P(gs_prim_buffer_depth); P(max_gs_waves_per_vgt); P(pcie_gen);
    P(cu_ao_bitmap[0][0]); P(high_va_offset); P(high_va_max); P(pa_sc_tile_steering_override);
    P(tcc_disabled_mask); P(min_engine_clock); P(min_memory_clock); P(tcp_cache_size);
    P(vram_type);
  }
  q("memory", AMDGPU_INFO_MEMORY, 0, buf, sizeof(struct drm_amdgpu_memory_info), 0, 0, 0, 0);
  {
    struct drm_amdgpu_memory_info *m = (void *)buf;
    printf("  vram total=%llu cpu_accessible=%llu usage=%llu max_alloc=%llu\n",
      (unsigned long long)m->vram.total_heap_size,(unsigned long long)m->cpu_accessible_vram.total_heap_size,
      (unsigned long long)m->vram.heap_usage,(unsigned long long)m->vram.max_allocation);
    printf("  gtt total=%llu usage=%llu max_alloc=%llu\n",(unsigned long long)m->gtt.total_heap_size,
      (unsigned long long)m->gtt.heap_usage,(unsigned long long)m->gtt.max_allocation);
  }
  q("vram_gtt", AMDGPU_INFO_VRAM_GTT, 0, buf, sizeof(struct drm_amdgpu_info_vram_gtt), 0, 0, 0, 0);
  q("gds_config", AMDGPU_INFO_GDS_CONFIG, 0, buf, sizeof(struct drm_amdgpu_info_gds), 0, 0, 0, 0);
  q("vbios_size", AMDGPU_INFO_VBIOS, 0, buf, 4, AMDGPU_INFO_VBIOS_SIZE, 0, 0, 0);
  q("vbios_info", AMDGPU_INFO_VBIOS, 0, buf, sizeof(struct drm_amdgpu_info_vbios), AMDGPU_INFO_VBIOS_INFO, 0, 0, 0);
  q("vbios_image", AMDGPU_INFO_VBIOS, 0, buf, 44544, AMDGPU_INFO_VBIOS_IMAGE, 0, 0, 0);
  q("num_handles", AMDGPU_INFO_NUM_HANDLES, 0, buf, sizeof(struct drm_amdgpu_info_num_handles), 0, 0, 0, 0);
  q("vce_clock_table", AMDGPU_INFO_VCE_CLOCK_TABLE, 0, buf, sizeof(struct drm_amdgpu_info_vce_clock_table), 0, 0, 0, 0);
  for (v = 1; v <= 0xa; v++) { char n[48]; snprintf(n, sizeof n, "sensor_%u", v); q(n, AMDGPU_INFO_SENSOR, 0, buf, 4, v, 0, 0, 0); }
  for (v = 0; v < 2; v++) { char n[48]; snprintf(n, sizeof n, "video_caps_%s", v ? "encode" : "decode");
    q(n, AMDGPU_INFO_VIDEO_CAPS, 0, buf, sizeof(struct drm_amdgpu_info_video_caps), v, 0, 0, 0); }
  q("max_ibs_gfx", AMDGPU_INFO_MAX_IBS, 0, buf, 4 * AMDGPU_HW_IP_NUM, 0, 0, 0, 0);
  q("uq_fw_areas", AMDGPU_INFO_UQ_FW_AREAS, 0, buf, 64, 0, 0, 0, 0);
  q("gpuvm_fault", AMDGPU_INFO_GPUVM_FAULT, 0, buf, 64, 0, 0, 0, 0);
  q("timestamp", AMDGPU_INFO_TIMESTAMP, 0, buf, 8, 0, 0, 0, 0);
  return 0;
}
