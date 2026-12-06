# Raphael (Ryzen 9 7950X iGPU) golden data for amdgpu host tests and `amdgpu.fake`

Captured read-only on the running Linux amdgpu of the desktop (kernel in `userspace/kernel.txt`, Mesa 26.3.1,
linux-firmware-amdgpu 20261124). Nothing was changed on the machine. `capture.sh` reproduces everything
(needs passwordless sudo for debugfs/ACPI reads only); `info-probe.c` is the INFO probe it builds.

Identity: PCI 1002:164e rev c1, subsystem 1043:8877, IP discovery says GC 10.3.6, SDMA 5.2.6, VCN/JPEG 3.1.2,
PSP 13.0.5, SMU 13.0.5, DCN 3.1.5, NBIO/MMHUB per `sysfs/ip_discovery-tree.txt`.
(The design's "section 0 table" governs; note the driver binds `gfx_v10_0`, `sdma_v5_2`, `vcn_v3_0`, `psp_v13_0`.)

| Path | What | How captured |
|---|---|---|
| `ip_discovery.bin` | raw IP discovery table (binary, signature 0x28211407, 10240 bytes) | `sudo cat /sys/kernel/debug/dri/0000:10:00.0/amdgpu_discovery` (debugfs reports size 0 but reads fully) |
| `vbios.bin` | ATOM BIOS image as amdgpu uses it (102-RAPHAEL-008, 44544 bytes) | `sudo cat .../amdgpu_vbios` (also readable unprivileged via `AMDGPU_INFO_VBIOS_IMAGE`, `info/vbios_image.bin`) | **Not committed** (OEM image, no redistribution licence): `capture.sh` writes it locally; tests skip when absent.
| `vfct.bin` | ACPI VFCT table (header + VBIOS image record) | `sudo cat /sys/firmware/acpi/tables/VFCT` | **Not committed** (same reason).
| `fw/*.zst` | the 11 distinct firmware files this ASIC loads, unmodified | copied from `/usr/lib/firmware/amdgpu` (Arch `linux-firmware-amdgpu`). `gc_10_3_6_mec2` is a symlink to `gc_10_3_6_mec`, not duplicated. Hashes of compressed and decompressed forms in `fw/SHA256.txt` |
| `fw/LICENSE.amdgpu` | licence from the package | see below |
| `info/*.bin`, `info/INDEX.txt` | `AMDGPU_INFO_*` ioctl results as raw struct bytes, plus a decoded text index (dev_info fields, memory heaps) | `info-probe.c`, unprivileged via `/dev/dri/renderD128`. Failed queries (EINVAL/EOPNOTSUPP) appear in INDEX.txt without a .bin. Sensors, usage counters and memory heap usage are live values, only the static fields are golden |
| `debugfs/*.txt` | `amdgpu_firmware_info` (ucode versions), `amdgpu_gca_config`, `amdgpu_pm_info`, `amdgpu_sensors`, `amdgpu_gfxoff_status`, DM capabilities and DMUB state, GDS/GWS/OA, `name` | `sudo cat` of debugfs files |
| `sysfs/device-attrs.txt`, `lspci-vvnn.txt`, `pci-config-first256.hex` | PCI identity, BARs, link, clocks | sysfs and `lspci -vvnn` (serial-number lines filtered) |
| `sysfs/ip_discovery-tree.txt` | the kernel's parsed view of the discovery table (per-IP versions, bases) | walk of `/sys/class/drm/card1/device/ip_discovery` |
| `sysfs/drm-planes-modetest.txt` | planes, `IN_FORMATS` modifier lists per plane, plane/CRTC properties | `modetest -M amdgpu -p`; gamma LUT hex dropped; no connector/EDID output captured |
| `umr/idle/regs.txt`, `hubp-dcsurf.txt`, `otg-timing.txt`, `kernel.txt` | 1854 DCN 3.1.5 display registers (HUBP, HUBPREQ, HUBPRET, OTG, ODM, OPPBUF, MPC_OUT, MPCC, CNVC, CURSOR, DPP_TOP, DSCL, FMT, DP_STREAM_ENC, DIG, DCHUBBUB, DC_) as `regNAME => 0xVALUE`, `hubp-dcsurf.txt`/`otg-timing.txt` are filtered subsets | `umr-capture.sh idle` (`sudo umr -r amd164e.dcn315.reg<NAME>`, read mode only, umr 1.0.11). **Caveat:** at capture time both connectors were `connected` but `disabled` (no DRM master scanning out on card1, tty1 session only), so the HUBP/DPP/CNVC/DSCL/CURSOR blocks read 0 (idle pipes, no surface programmed); OTG0/OTG1 hold the GOP/firmware-left timing (OTG0 4400x2250 total, OTG1 4000x2222 total, see `otg-timing.txt`). No DCC surface was live, and no video capture exists. Re-run `umr-capture.sh <tag>` while a compositor scans out to get surface address, pitch, swizzle and DCC meta registers |
| `userspace/` | `vulkaninfo`, `vainfo`, `glxinfo -B`, `eglinfo -B`, package versions, amdgpu lines of the boot kernel log | the commands named |

## Licence of the firmware
`fw/LICENSE.amdgpu` (AMD, 2024) permits reproducing and distributing copies of the microcode **in binary form only**,
free of fees, provided the copyright and permission notice and the disclaimers are reproduced with the software
(hence `LICENSE.amdgpu` sits next to the blobs), and with **no reverse engineering, decompilation or disassembly**.
The blobs are committed unmodified (as compressed by the distribution). Host tests must only parse header fields
(sizes, versions, offsets), never disassemble. `vbios.bin`/`vfct.bin` are the OEM (ASUS/AMD) ATOM BIOS image: the
design requires them as parser input; if the licence of that image is ever in doubt, replace with hashes and a
`capture.sh` run on the owner's machine.

## Scrubbing
No serial numbers, MACs or monitor EDIDs are present (EDID/connector dumps were not captured, `lspci` serial lines
were filtered). The only UUIDs are Vulkan driver/cache identifiers derived from the Mesa build and PCI address.
Per-process debugfs files (`amdgpu_gem_info`, `amdgpu_vm_info`) were excluded because they list process names.

## Not captured (follow-up)
- LD_PRELOAD ioctl logs of `vainfo`, `vkcube`, `es2gears`, `ffmpeg -hwaccel vaapi` (A0e item, separate step; `vkcube`,
  `ffmpeg` present, `es2gears` not checked).
- Init register trace (`trace_event=amdgpu:amdgpu_device_wreg/rreg`): needs a reboot and a user-approved boot.
- `umr` HUBP/DCSURF dumps during a live DCC scanout: umr is installed now and the idle dump is in `umr/`, but nothing scanned out on card1 (see the `umr/` row); the video-playing capture is missing.
- `amdgpu_regs*`, `amdgpu_wave`, `amdgpu_gpr`, `amdgpu_test_ib`, `amdgpu_benchmark`, `gpu_recover`: skipped as not read-only-safe.
- `AMDGPU_INFO_FW_VERSION` for TA (needs per-TA index) and `AMDGPU_INFO_NUM_HANDLES` returned EINVAL.
