#!/bin/bash
# Read-only capture of golden data from the running Linux amdgpu (Raphael iGPU, 1002:164e).
# Run as the desktop user; the sudo parts only READ debugfs/sysfs/ACPI tables. Changes nothing.
# Usage: capture.sh   (from this directory)
set -u
cd "$(dirname "$0")"
D=/sys/kernel/debug/dri/0000:10:00.0; S=/sys/class/drm/card1/device
SU="sudo"
mkdir -p info fw debugfs sysfs userspace
# 1. IP discovery binary (debugfs file reports size 0 but reads the cached table), VBIOS, VFCT
$SU cat $D/amdgpu_discovery > ip_discovery.bin
$SU cat $D/amdgpu_vbios > vbios.bin
$SU cat /sys/firmware/acpi/tables/VFCT > vfct.bin
# 2. firmware: unmodified .zst files as shipped by linux-firmware-amdgpu (Arch)
for f in gc_10_3_6_{ce,me,pfp,mec,rlc} sdma_5_2_6 psp_13_0_5_{toc,asd,ta} vcn_3_1_2 dcn_3_1_5_dmcub; do
  cp -L /usr/lib/firmware/amdgpu/$f.bin.zst fw/ ; done
cp /usr/share/licenses/linux-firmware-amdgpu/LICENSE.amdgpu fw/
( cd fw; for f in *.zst; do printf '%s %s ' "$f" "$(sha256sum < $f | cut -c1-64)"; zstd -dc $f | sha256sum | cut -c1-64; done ) > fw/SHA256.txt
# 3. INFO ioctls (unprivileged, renderD128)
gcc -O1 -w -I/usr/include/libdrm -o /tmp/info-probe info-probe.c && /tmp/info-probe info > info/INDEX.txt
rm -f info/timestamp.bin info/gpuvm_fault.bin; sed -i '/^timestamp\|^gpuvm_fault/d' info/INDEX.txt
# 4. debugfs text files (safe, read-only ones only; no benchmark/recover/evict/test_ib/preempt/regs/wave/gpr)
for f in amdgpu_firmware_info amdgpu_gca_config amdgpu_vram \
         amdgpu_pm_info amdgpu_sensors amdgpu_gfxoff_status \
         amdgpu_dm_capabilities amdgpu_dm_dmub_fw_state name amdgpu_gds_mm amdgpu_gws_mm amdgpu_oa_mm; do
  $SU cat $D/$f > debugfs/$f.txt 2>/dev/null || rm -f debugfs/$f.txt; done
# 5. sysfs
for f in vendor device subsystem_vendor subsystem_device revision class vbios_version \
         mem_info_vram_total mem_info_vis_vram_total mem_info_gtt_total pp_dpm_sclk pp_dpm_mclk pp_dpm_socclk pp_dpm_fclk \
         pp_dpm_dcefclk pp_dpm_vclk pp_dpm_dclk current_link_speed current_link_width max_link_speed max_link_width \
         power_dpm_force_performance_level; do
  printf '%s: ' $f; cat $S/$f 2>/dev/null | tr '\n' ';'; echo; done > sysfs/device-attrs.txt
$SU lspci -s 10:00.0 -vvnn | grep -vi "serial number" > sysfs/lspci-vvnn.txt
$SU xxd $S/config | head -16 > sysfs/pci-config-first256.hex
grep -E 'Region|BAR' sysfs/lspci-vvnn.txt >/dev/null
( cd $S/ip_discovery && find . -type f -o -type l | sort | while read p; do echo "$p = $(cat $p 2>/dev/null | tr '\n' ' ')"; done ) > sysfs/ip_discovery-tree.txt
# 6. DRM planes / modifiers (IN_FORMATS), long LUT hex lines dropped; no EDID/connector dump
modetest -M amdgpu -p 2>&1 | python3 -I -c 'import sys,re
for l in sys.stdin:
    if not re.fullmatch(r"\t+[0-9a-f]{16,}\n?",l): sys.stdout.write(l)' > sysfs/drm-planes-modetest.txt
# 7. userspace
vulkaninfo > userspace/vulkaninfo.txt 2>&1
vainfo > userspace/vainfo.txt 2>&1
glxinfo -B > userspace/glxinfo-B.txt 2>&1
eglinfo -B > userspace/eglinfo-B.txt 2>&1
uname -r > userspace/kernel.txt; pacman -Q mesa vulkan-radeon libdrm linux-firmware-amdgpu libva-mesa-driver 2>/dev/null > userspace/packages.txt
$SU journalctl -k -b | grep -E 'amdgpu|\[drm\]' | sed 's/^[A-Za-z]* [0-9]* [0-9:]* [^ ]* //' > userspace/kernel-amdgpu-init.log
# 8. umr register READS of the DCN 3.1.5 display pipeline (HUBP/HUBPREQ DCSURF, OTG timing, MPC, DIG, DCHUBBUB...), read-only
./umr-capture.sh idle
