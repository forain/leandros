# Mesa and the GL/Vulkan userland stack

LeandrOS takes Mesa from signed APKs, the `mesa-leandros` packages of the project's own repository: a gallium megadriver with `zink`, `virgl` and `softpipe` plus the native drivers of the supported GPUs, the Vulkan ICDs, and Alpine's Khronos Vulkan loader, linked against Alpine's dynamic musl. This page covers where the stack comes from, which patches it carries and why, and what the Raspberry Pi 5's `v3d` driver requires of the kernel.

## Overview

| Component | Source | Notes |
|---|---|---|
| `libgallium-<version>.so` | `mesa-leandros-dri-gallium` | megadriver: `zink`, `virgl`, `softpipe`, and `iris` (x86_64) or `v3d` (aarch64) |
| radeonsi | `mesa-leandros-dri-radeonsi`, `-va-radeonsi` | x86_64: OpenGL and VA-API on AMD GPUs |
| `libEGL.so.1`, `libGLESv2.so.2`, `libgbm.so.1`, `gbm/dri_gbm.so` | `mesa-leandros-egl`, `-gles`, `-gbm` | no glvnd; `libgbm` `dlopen`s `dri_gbm.so`; there is no desktop `libGL` |
| `libvulkan_virtio.so` + `virtio_icd.<arch>.json` | `mesa-leandros-vulkan-virtio` | Venus ICD |
| `libvulkan_intel.so`, `libvulkan_nouveau.so`, `libvulkan_radeon.so` | `mesa-leandros-vulkan-intel`, `-nouveau`, `-radeon` | x86_64: ANV, NVK (through the nouveau UAPI, [pc.md](../hardware/pc.md#stage-m5m6-the-nouveau-uapi-and-nvk), with Zink on top for GL) and RADV |
| `libvulkan_broadcom.so` | `mesa-leandros-vulkan-broadcom` | aarch64: `v3dv` for the Raspberry Pi 5 |
| `libvulkan.so.1` | Alpine `vulkan-loader` | needed by Zink, which has no other way to find an ICD |
| `gpuprobe`, `es31test`, `vkprobe`, `vkquery` | [`ports/gputests`](../../ports/gputests) | test tools; `gpuprobe caps` prints the capsets (`GETPARAM`), `gpuprobe gl` does GBM + EGL as smithay does it (exit 2 on a software renderer) |
| libdrm | the project's own build ([`ports/mesa/build-libdrm.sh`](../../ports/mesa/build-libdrm.sh)) | held back in the package lock (`ports/alpine/held`) |

## How it is built

### The packages

The recipe is `leandros/mesa-leandros` in [forain/leandros-apk](https://github.com/forain/leandros-apk): Alpine's `mesa` APKBUILD with another driver selection and the patches below, built natively for each architecture. [`ports/alpine/world`](../../ports/alpine/world) lists the common packages and `world.x86_64` / `world.aarch64` the drivers of one architecture; the versions and hashes are pinned in `ports/alpine/<arch>.lock` ([Ports](../userland/ports.md#how-ports-are-built)). The packages provide Alpine's `mesa-*` names, so other packages' dependencies are met; `mesa-gl` stays held because there is no `libGL`.

All parts come out of one source tree, so Zink and the Venus ICD are ABI-consistent. The megadriver is built without LLVM.

[`scripts/mkfs-f2fs-populated.py`](../../scripts/mkfs-f2fs-populated.py) stops if the megadriver, EGL, GLES, GBM, the loader, the Venus ICD or `00-mesa-defaults.conf` is missing from the package set, or if a driver has no GNU build-id note (Mesa's shader cache reads it and faults without one). A Raspberry Pi 5 image also needs the broadcom ICD.

### Patches

The patches are part of the package recipe:

- `0001-egl-robust-access-unsupported-is-bad-attribute` — return `EGL_BAD_ATTRIBUTE` instead of `EGL_BAD_MATCH` when a robust context is requested on a driver without robust buffer access. wgpu retries without robustness only on `BAD_ATTRIBUTE`, so on virgl over a host GL without robust access (ANGLE on macOS) it never got a context and every libcosmic client fell back to the CPU.
- `0002-virgl-no-triangle-fans-on-gles-hosts` — on hosts flagged GLES, draw triangle fans as indexed lists. MoltenVK draws only the first triangle of a fan, and Mesa's scissored clears are 4-vertex fans, so half of every such clear was lost.

- `0003-v3dv-single-device-display-fd` — on the Raspberry Pi 5 there is one v3d device with a primary and a render node and no separate display device. `v3dv` normally opens the display device of the pair (`vc4`) as its display fd, and the Wayland WSI needs a DRM fd to initialise and to compare against; the patch opens the v3d primary node as the display fd when no other display device was found. `libvulkan_broadcom.so` (`v3dv`, built with `VKDRV=...,broadcom` on aarch64, no LLVM) is the Pi's Vulkan ICD.

- `0004-v3d-driconf-cosmic-comp-nonmsaa-texture-limit` — adds a `v3d_nonmsaa_texture_size_limit` entry for `cosmic-comp` to `00-mesa-defaults.conf` (the same shape as upstream's labwc entry); see [drirc](#drirc).

Two properties of upstream Mesa matter on the Pi: V3D 7.1 framebuffers may be up to 7680 px (`max_framebuffer_size`), and `V3D_WEBGPU_OVERRIDE` makes `v3dv` report the limits and features Dawn/wgpu require (`maxImageDimension2D` 8192). Without it iced's wgpu falls back to its downlevel limits (2048) and panics on bigger surfaces. `/bin/gpu-env` exports `V3D_WEBGPU_OVERRIDE=1` once the v3d probe passes.

The first two are scoped to the hosts that need them; the request still fails, or the fan is still drawn, everywhere else.

### drirc

Mesa reads per-application driver options (driconf) at run time from `/usr/share/drirc.d`; the packages ship `00-mesa-defaults.conf` there. The option the Pi needs is in that file (patch 0004):

```xml
<device driver="v3d">
    <application name="cosmic-comp" executable="cosmic-comp">
        <option name="v3d_nonmsaa_texture_size_limit" value="true" />
    </application>
</device>
```

Why: at 4K, cosmic-comp's blur capture asks GL for a non-multisampled texture of 4140x2460 (150 px of padding). v3d GL caps textures at 4096 unless this option raises the cap to 7680, so every frame failed and smithay reset its swapchain, allocating a 33 MB BO and a framebuffer per retry. With the entry the idle desktop does no allocation and the compositor's CPU time halves. It applies to the `cosmic-comp` executable only; no COSMIC source is patched. To add another per-application option, ship another `drirc.d/*.conf` with an `<application>` block.

### Properties worth knowing

- Modern Mesa has no per-driver `dri/*_dri.so`: the drivers are the megadriver, linked as a hard `NEEDED`, and the only runtime `dlopen` is `libgbm` → `dri_gbm.so`.
- smithay and cosmic-comp link only `libgbm`, `libinput`, `libseat`, `libudev`, `libxkbcommon`, `libdisplay-info`, `libpixman` and `libc`; EGL, GLES and Vulkan are `dlopen`ed at runtime.

The former in-tree build (first cross-compiled on a Mac, then in an Alpine container) is recorded in [`ports/mesa/NOTES.md`](../../ports/mesa/NOTES.md).

### Why there is no llvmpipe

llvmpipe was built (Alpine, LLVM 19) when software rendering was still the plan, and crashed at screen creation on LeandrOS while the identical binary ran on Linux. The root cause was the kernel, not LLVM: `sys_mmap` honoured a non-`MAP_FIXED` address hint verbatim and its bump allocator did not account for hinted mappings, so a later unhinted allocation collided with a JIT region and failed with `ENOMEM`. Linux treats the hint as advisory (now fixed: `cb5a466`). A separate "null `__DRI*` extension" crash was likewise the kernel: `mincore` was a stub returning success, so Mesa's `_eglPointerIsDereferenceable((void*)3)` said yes and misread a `wl_egl_window` version field as a pointer (`30a4cb9`). Both are lessons in reading a userland crash as a kernel conformance bug first.

With the [GPU-only policy](README.md#gpu-only-rendering-policy), a faster software renderer stopped being a goal; softpipe is kept only so a guest without host 3D can still run headless tests, and a COSMIC session on it requires an explicit opt-in.

## v3d for the Raspberry Pi 5

The Pi 5's GPU (V3D 7.1) is a `v3d` DRM device. The driver is in the aarch64 megadriver and needs no LLVM: v3d compiles through NIR and Broadcom's own QPU backend.

**Single-device design.** Upstream Raspberry Pi OS splits display (`vc4`) and render (`v3d`) into two DRM devices joined by a `renderonly` object. LeandrOS reports `v3d` on both card0 and the render node instead. `ro == NULL` is upstream's primary path, not an edge case: the plain pipe-loader entry `v3d_drm_screen_create()` passes NULL, and the renderonly variant is called from exactly one place. `PIPE_BIND_SCANOUT` forces linear allocation regardless of `ro`, which is what a firmware framebuffer needs, and a KMS handle is the v3d GEM handle directly — valid for `ADDFB2` on the same device.

**The kernel contract v3d imposes** (satisfied by the stub backend described in [drm-kms.md](drm-kms.md#the-v3d-backend) and by the real driver, [pi-kms.md](pi-kms.md#v3d-kernel-rules)):

1. The DRM driver name must be exactly `v3d` — the loader plain-`strcmp`s it; anything else silently falls back to software, the same failure the virgl path hit with `leandros-drm`.
2. `DRM_IOCTL_V3D_GET_PARAM` is probed first and hard-fails screen creation if `CORE0_IDENT0`/`IDENT1` error. The version decodes as `major*10 + minor`, so V3D 7.1 reports 7 and 1. `MAX_PERF_COUNTERS` must be **0**: a non-zero count makes Mesa issue `PERFMON_GET_COUNTER`, and a failing perf-counter init fails screen creation.
3. `CREATE_BO` must accept non-round sizes: resources are over-allocated by 64 bytes (`V3D_TFU_READAHEAD_SIZE`) or 4 bytes for buffers.

Two integration hazards the single-device choice creates:

- **Linear stride is tightly packed** (`width × cpp`, no alignment for 2D): 1920×1080 XRGB8888 has a stride of exactly 7680. The firmware framebuffer's pitch comes from the mailbox and may not match, in which case the scanout path must accept the tight pitch or blit.
- A caller passing an explicit modifier list for a scanout resource must include `DRM_FORMAT_MOD_LINEAR`, or allocation fails with "Unsupported modifier requested"; `IN_FORMATS` must therefore advertise linear.

The `drm_version` string-length convention elsewhere in the tree counts the trailing NUL and works by self-consistency; the three-character `v3d` exposed it, and the v3d arm reports the true length. See [Raspberry Pi 5](../hardware/raspberry-pi-5.md).

## Limitations and open work

- There is no desktop OpenGL library (`libGL.so.1`); programs must use EGL with GLES, or Vulkan.
- v3d: the kernel backend is real on the Pi (see [drm-kms.md](drm-kms.md#the-v3d-backend) and [pi-kms.md](pi-kms.md)) and COSMIC renders on it on a real monitor, at 4K@30 too. wgpu's GLES backend cannot run on v3d (no vertex-stage storage buffers), so `gpu-env` runs libcosmic clients on `v3dv` Vulkan there.
- NVK needs the `nvidia` kernel driver (see [PC hardware](../hardware/pc.md)).

## Code and tests

- [`ports/mesa/`](../../ports/mesa) — libdrm, libffi and libwayland builds for the cross sysroot, `ssp_guard.c`, and the history of the in-tree Mesa build ([`NOTES.md`](../../ports/mesa/NOTES.md)).
- [`ports/gl-stack/`](../../ports/gl-stack) — the dynamic-musl Rust recipe and cross files ([`NOTES.md`](../../ports/gl-stack/NOTES.md)).
- [`ports/greetd/data/gpu-env`](../../ports/greetd/data/gpu-env) — runtime driver selection.
- `drmsmoke --arm-v3d` exercises the v3d UAPI.

## See also

- [zink-and-virgl.md](zink-and-virgl.md), [vulkan-venus.md](vulkan-venus.md), [pi-kms.md](pi-kms.md).
- [Ports](../userland/ports.md) — every third-party port.
- [Raspberry Pi 5](../hardware/raspberry-pi-5.md), [PC hardware](../hardware/pc.md).
