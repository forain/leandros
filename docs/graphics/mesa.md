# Mesa and the GL/Vulkan userland stack

LeandrOS takes Mesa from its own signed APK repository: the packages `mesa-leandros-*`, built like Alpine's Mesa with five small patches. They hold one gallium megadriver (`zink`, `virgl`, `softpipe`, plus `v3d` on aarch64 and `iris` and `radeonsi` on x86_64) and the Vulkan drivers of each architecture. This page covers where the stack comes from, which patches it carries, and what the Raspberry Pi 5's `v3d` driver requires of the kernel.

## Overview

| Component | Source | Notes |
|---|---|---|
| `libgallium-<version>.so` | `mesa-leandros-dri-gallium` | the megadriver; the version is the one pinned in `ports/alpine/<arch>.lock` |
| `libEGL.so.1`, `libGLESv2.so.2`, `libgbm.so.1`, `gbm/dri_gbm.so` | `mesa-leandros-egl`, `-gles`, `-gbm` | no glvnd; `libgbm` `dlopen`s `dri_gbm.so` |
| `libvulkan_virtio.so` + `virtio_icd.<arch>.json` | `mesa-leandros-vulkan-virtio` | Venus ICD |
| `libvulkan_broadcom.so` | `mesa-leandros-vulkan-broadcom` (aarch64) | `v3dv`, the Pi 5's Vulkan driver |
| `libvulkan_nouveau.so` and the Intel and AMD drivers | `mesa-leandros-vulkan-*` (x86_64) | NVK is used on the real RTX 3070 through the nouveau UAPI ([pc.md](../hardware/pc.md#stage-m5m6-the-nouveau-uapi-and-nvk)), with Zink on top for GL |
| `libvulkan.so.1` | Alpine `vulkan-loader` | needed by Zink, which has no other way to find an ICD |
| `gpuprobe` | [`ports/gputests/gpuprobe.c`](../../ports/gputests/gpuprobe.c) | `caps` (capsets via `GETPARAM`) and `gl` (GBM + EGL as smithay does it; exit 2 on a software renderer) |
| libdrm, libwayland, libffi, expat, zlib, libdisplay-info | Alpine and [`ports/mesa`](../../ports/mesa/README.md) | the rest of the closure |

Every library runs under `ld-musl`. Programs that consume the stack (kmscube, cosmic-comp, smithay's anvil) are built the same way; see [libc](../userland/libc.md).

## Where it comes from

The source package is [`leandros/mesa-leandros`](https://github.com/forain/leandros-apk/tree/main/leandros/mesa-leandros) in the repository of the LeandrOS packages ([Ports](../userland/ports.md)). `ports/alpine/world` and `world.<arch>` name the packages the image installs, and `ports/alpine/<arch>.lock` pins version and SHA-256 of each. `scripts/mkfs-f2fs-populated.py` refuses an image without the megadriver, the Venus driver or Mesa's `drirc.d` defaults, and one whose drivers have no build id. `mesa-gl` is held back. Up to Mesa 25.3.6 the stack was built in this repository; [`NOTES.md`](../../ports/mesa/NOTES.md) keeps that history.

### Patches

They are files of the source package:

- `0001-egl-robust-access-unsupported-is-bad-attribute`: return `EGL_BAD_ATTRIBUTE` instead of `EGL_BAD_MATCH` when a robust context is requested on a driver without robust buffer access. wgpu retries without robustness only on `BAD_ATTRIBUTE`, so on virgl over a host GL without robust access (ANGLE on macOS) it never got a context and every libcosmic client fell back to the CPU.
- `0002-virgl-no-triangle-fans-on-gles-hosts`: on hosts flagged GLES, draw triangle fans as indexed lists. MoltenVK draws only the first triangle of a fan, and Mesa's scissored clears are 4-vertex fans, so half of every such clear was lost.
- `0003-v3dv-single-device-display-fd`: on the Raspberry Pi 5 there is one v3d device with a primary and a render node and no separate display device. `v3dv` normally opens the display device of the pair (`vc4`) as its display fd, and the Wayland WSI needs a DRM fd to initialise and to compare against; the patch opens the v3d primary node as the display fd when no other display device was found.
- `0004-v3d-driconf-cosmic-comp-nonmsaa-texture-limit`: a `v3d_nonmsaa_texture_size_limit` entry for `cosmic-comp` in `00-mesa-defaults.conf`; see [drirc](#drirc).
- `0005-v3d-tfu-copy-for-blits-from-linear`: `v3d` cannot sample a linear image, so `glBlitFramebuffer` from one first makes a tiled copy. Upstream makes it with `util_resource_copy_region`: the CPU waits for the GPU, then copies the whole image, about 10 ms at 1920x1080. The scan-out buffer is linear, and cosmic-comp blits from it for every blurred element. The patch lets the texture formatting unit (TFU) make the copy; the CPU copy stays as the fallback. See [What a COSMIC frame costs](pi-kms.md#what-a-cosmic-frame-costs).

The first two are scoped to the hosts that need them; the request still fails, or the fan is still drawn, everywhere else.

An older patch 0004 (V3D 7.1 framebuffers up to 7680 px and `V3D_WEBGPU_OVERRIDE`) is part of Mesa since 26.3. With the override `v3dv` reports the limits Dawn and wgpu require (`maxImageDimension2D` 8192); without it iced's wgpu falls back to its downlevel limits (2048) and panics on bigger surfaces. `/bin/gpu-env` exports `V3D_WEBGPU_OVERRIDE=1` once the v3d probe passes.

### drirc

Mesa reads per-application driver options (driconf) at run time from `/usr/share/drirc.d/00-mesa-defaults.conf`, which comes with the package. Patch 0004 adds this for the `v3d` driver:

```xml
<application name="cosmic-comp" executable="cosmic-comp">
    <option name="v3d_nonmsaa_texture_size_limit" value="true" />
</application>
```

Why: at 4K, cosmic-comp's blur capture asks GL for a non-multisampled texture of 4140x2460 (150 px of padding). v3d GL caps textures at 4096 unless this option raises the cap to 7680, so every frame failed and smithay reset its swapchain, allocating a 33 MB BO and a framebuffer per retry. With the entry the idle desktop does no allocation and the compositor's CPU time halves. It applies to the `cosmic-comp` executable only; no COSMIC source is patched. A further per-application option does not need a patch: another file in `drirc.d` does it.

### Where it started: cross-compiling on a Mac

At first Mesa was cross-built on macOS with `zig cc` as the musl cross-compiler (the meson cross files in [`ports/gl-stack`](../../ports/gl-stack) and [`NOTES.md`](../../ports/mesa/NOTES.md) record it). That proved the port had no musl-isms at all — the whole tree compiled — and needed only host fixes: Python `mako`/`packaging`/`pyyaml` visible to ninja as well as meson, Bison ≥ 3 ahead of Apple's 2.3, a wrapper that merges `-Wl,--version-script <path>` into one argument (zig rejects the positional path) and rewrites argv without word-splitting, linking libffi's `.so` by hand (darwin libtool cannot emit a Linux ELF `.so`), and a native meson file for `wayland-scanner` (meson clears `PKG_CONFIG_PATH` for native dependencies in a cross build). Useful facts it established:

- Modern Mesa has no per-driver `dri/*_dri.so`: the drivers are the megadriver, linked as a hard `NEEDED`, and the only runtime `dlopen` is `libgbm` → `dri_gbm.so`.
- `EGL_WL_bind_wayland_display` is double-gated (a `legacy-wayland` meson option, then dmabuf import/export support at runtime), so it is never advertised on a software display; software Wayland clients use `wl_shm`.
- smithay and cosmic-comp link only `libgbm`, `libinput`, `libseat`, `libudev`, `libxkbcommon`, `libdisplay-info`, `libpixman` and `libc`; EGL, GLES and Vulkan are `dlopen`ed at runtime. A smithay build-script probe silently falls back to older GBM entry points when the cc wrapper passes a four-part target triple — non-fatal, but worth fixing in a production build.

The zig route was replaced because the GPU drivers needed a C++ runtime and (for NVK) LLVM and Rust, which Alpine supplies natively.

### Why there is no llvmpipe

llvmpipe was built (Alpine, LLVM 19) when software rendering was still the plan, and crashed at screen creation on LeandrOS while the identical binary ran on Linux. The root cause was the kernel, not LLVM: `sys_mmap` honoured a non-`MAP_FIXED` address hint verbatim and its bump allocator did not account for hinted mappings, so a later unhinted allocation collided with a JIT region and failed with `ENOMEM`. Linux treats the hint as advisory (now fixed: `cb5a466`). A separate "null `__DRI*` extension" crash was likewise the kernel: `mincore` was a stub returning success, so Mesa's `_eglPointerIsDereferenceable((void*)3)` said yes and misread a `wl_egl_window` version field as a pointer (`30a4cb9`). Both are lessons in reading a userland crash as a kernel conformance bug first.

With the [GPU-only policy](README.md#gpu-only-rendering-policy), a faster software renderer stopped being a goal; softpipe is kept only so a guest without host 3D can still run headless tests, and a COSMIC session on it requires an explicit opt-in. `kms_swrast` needs card0: the render node refuses dumb buffers and framebuffers as Linux does.

### Packaging landmines

- The megadriver's dependencies are not optional: without `libzstd.so.1` the loader fails with `MESA-LOADER: failed to open dri`, GBM creation fails, and cosmic-comp panics in `Failed to load LibEGL`.
- Mesa's disk cache reads the build id of the driver; a driver linked without one faults when the screen is created.

## v3d for the Raspberry Pi 5

The Pi 5's GPU (V3D 7.1) is a `v3d` DRM device. Before 2026-08-20 every checked-in Mesa script pinned `-Dgallium-drivers=softpipe`, so no image had v3d and no kernel V3D work could have mattered (`5a40318`). It now builds for aarch64:

- **No LLVM** — v3d compiles through NIR and Broadcom's own QPU backend, which sidesteps the blocker that killed llvmpipe.
- The megadriver grew by 6.2 MB and its `DT_NEEDED` graph is byte-identical, so the runtime closure is unchanged.

**Single-device design.** Upstream Raspberry Pi OS splits display (`vc4`) and render (`v3d`) into two DRM devices joined by a `renderonly` object. LeandrOS reports `v3d` on both card0 and the render node instead. `ro == NULL` is upstream's primary path, not an edge case: the plain pipe-loader entry `v3d_drm_screen_create()` passes NULL, and the renderonly variant is called from exactly one place. `PIPE_BIND_SCANOUT` forces linear allocation regardless of `ro`, which is what a firmware framebuffer needs, and a KMS handle is the v3d GEM handle directly — valid for `ADDFB2` on the same device.

**The kernel contract v3d imposes** (all satisfied by the stub backend described in [drm-kms.md](drm-kms.md#the-v3d-backend)) and now by the real driver ([pi-kms.md](pi-kms.md#v3d-kernel-rules)):

1. The DRM driver name must be exactly `v3d` — the loader plain-`strcmp`s it; anything else silently falls back to software, the same failure the virgl path hit with `leandros-drm`.
2. `DRM_IOCTL_V3D_GET_PARAM` is probed first and hard-fails screen creation if `CORE0_IDENT0`/`IDENT1` error. The version decodes as `major*10 + minor`, so V3D 7.1 reports 7 and 1. `MAX_PERF_COUNTERS` must be **0**: a non-zero count makes Mesa issue `PERFMON_GET_COUNTER`, and a failing perf-counter init fails screen creation.
3. `CREATE_BO` must accept non-round sizes: resources are over-allocated by 64 bytes (`V3D_TFU_READAHEAD_SIZE`) or 4 bytes for buffers.

In-guest under QEMU, with the backend armed, Mesa walked the entire kernel contract in source order — `GET_PARAM` for device info and features, perf-counter init — and accepted the device as V3D 7.1; disarmed, `kmscube` ran at ~100 fps on the same libraries as a control. `kmscube` then faulted inside Mesa userspace with no further ioctl, past the whole kernel interface; that fault is not yet root-caused.

Two integration hazards the single-device choice creates:

- **Linear stride is tightly packed** (`width × cpp`, no alignment for 2D): 1920×1080 XRGB8888 has a stride of exactly 7680. The firmware framebuffer's pitch comes from the mailbox and may not match, in which case the scanout path must accept the tight pitch or blit.
- A caller passing an explicit modifier list for a scanout resource must include `DRM_FORMAT_MOD_LINEAR`, or allocation fails with "Unsupported modifier requested"; `IN_FORMATS` must therefore advertise linear.

The `drm_version` string-length convention elsewhere in the tree counts the trailing NUL and works by self-consistency; the three-character `v3d` exposed it, and the v3d arm reports the true length. See [Raspberry Pi 5](../hardware/raspberry-pi-5.md).

## Limitations and open work

- Mesa is built and published by the package repository, so an image build needs the pinned packages (network or a mirror).
- v3d: the kernel backend is real on the Pi (see [drm-kms.md](drm-kms.md#the-v3d-backend) and [pi-kms.md](pi-kms.md)) and COSMIC renders on it on a real monitor, at 4K@30 too. wgpu's GLES backend cannot run on v3d (no vertex-stage storage buffers), so `gpu-env` runs libcosmic clients on `v3dv` Vulkan there.
- NVK ships but is only meaningful with the NVIDIA kernel bring-up (see [PC hardware](../hardware/pc.md)).

## Code and tests

- [`leandros/mesa-leandros`](https://github.com/forain/leandros-apk/tree/main/leandros/mesa-leandros) — `APKBUILD` and patches.
- [`ports/mesa/`](../../ports/mesa) — builds of libdrm, libffi and libwayland for the cross sysroot, `ssp_guard.c`, and the history of the former build ([`NOTES.md`](../../ports/mesa/NOTES.md)).
- [`ports/gputests/`](../../ports/gputests) — `gpuprobe`, `es31test`, `vkprobe`.
- [`ports/gl-stack/`](../../ports/gl-stack) — kmscube and the dynamic-musl Rust recipe ([`NOTES.md`](../../ports/gl-stack/NOTES.md)).
- [`ports/greetd/data/gpu-env`](../../ports/greetd/data/gpu-env) — runtime driver selection.
- `drmsmoke --arm-v3d` exercises the v3d UAPI.

## See also

- [zink-and-virgl.md](zink-and-virgl.md), [vulkan-venus.md](vulkan-venus.md), [pi-kms.md](pi-kms.md).
- [Ports](../userland/ports.md) — every third-party port.
- [Raspberry Pi 5](../hardware/raspberry-pi-5.md), [PC hardware](../hardware/pc.md).
