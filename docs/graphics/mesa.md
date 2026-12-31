# Mesa

LeandrOS takes Mesa from its own signed package repository: the `mesa-leandros-*` packages, Mesa 26.3 built as Alpine builds it, with five small patches. They hold one gallium driver library (`zink`, `virgl`, `softpipe`, with `v3d` on aarch64 and `iris` and `radeonsi` on x86_64) and the Vulkan drivers of each architecture.

## What is installed

| Component | Package | Notes |
|---|---|---|
| `libgallium-<version>.so` | `mesa-leandros-dri-gallium` | All GL drivers in one library. On x86_64 `mesa-leandros-dri-radeonsi` and `-va-radeonsi` add AMD. |
| `libEGL.so.1`, `libGLESv2.so.2`, `libgbm.so.1`, `gbm/dri_gbm.so` | `mesa-leandros-egl`, `-gles`, `-gbm` | No glvnd. `libgbm` loads `dri_gbm.so`; that is the only driver loaded at run time. |
| `libvulkan_virtio.so`, `virtio_icd.<arch>.json` | `mesa-leandros-vulkan-virtio` | Venus ([vulkan-venus.md](vulkan-venus.md)) |
| `libvulkan_broadcom.so` | `mesa-leandros-vulkan-broadcom` (aarch64) | `v3dv`, the Pi 5's Vulkan driver |
| Intel, NVIDIA and AMD Vulkan drivers | `mesa-leandros-vulkan-intel`, `-nouveau`, `-radeon` (x86_64) | ANV; NVK on the nouveau UAPI ([PC hardware](../hardware/pc.md#stage-m5m6-the-nouveau-uapi-and-nvk)), with Zink on top for GL; RADV |
| `/usr/share/drirc.d/00-mesa-defaults.conf` | `mesa-leandros` | Driver options per application ([drirc](#drirc)) |
| `libvulkan.so.1` | Alpine `vulkan-loader` | Zink finds its ICD only through the loader |
| libdrm, libwayland, libffi, expat, zlib, libzstd, libdisplay-info | Alpine | The rest of the closure |

The source package is [`leandros/mesa-leandros`](https://github.com/forain/leandros-apk/tree/main/leandros/mesa-leandros) ([Ports](../userland/ports.md)). `ports/alpine/world` and `world.<arch>` name the packages, and `ports/alpine/<arch>.lock` pins the version and SHA-256 of each. `mesa-gl` is held back. An image build therefore needs the pinned packages, from the network or a mirror.

`scripts/mkfs-f2fs-populated.py` refuses an image without the gallium library, the Venus driver or the `drirc.d` defaults, and one whose drivers have no build id (Mesa's disk cache reads the build id; a driver without one faults when the screen is created). Without `libzstd.so.1` the driver does not load (`MESA-LOADER: failed to open dri`).

Which driver a session uses is decided by [`/bin/gpu-env`](../../ports/greetd/data/gpu-env); see [Graphics](README.md#gpu-only-rendering-policy).

## Patches

The patches are files of the source package.

| Patch | Effect | Why |
|---|---|---|
| `0001-egl-robust-access-unsupported-is-bad-attribute` | `EGL_BAD_ATTRIBUTE` instead of `EGL_BAD_MATCH` when a robust context is asked of a driver without robust buffer access | wgpu retries without robustness only on `BAD_ATTRIBUTE`. On virgl over a host GL without robust access (ANGLE on macOS) it got no context. |
| `0002-virgl-no-triangle-fans-on-gles-hosts` | On hosts flagged GLES, triangle fans are drawn as indexed lists | MoltenVK draws only the first triangle of a fan, and Mesa's scissored clears are fans of four vertices. |
| `0003-v3dv-single-device-display-fd` | `v3dv` opens the v3d primary node as its display descriptor when there is no separate display device | The Pi 5 has one DRM device here ([below](#v3d-for-the-raspberry-pi-5)), and the Wayland window-system code needs a display descriptor. |
| `0004-v3d-driconf-cosmic-comp-nonmsaa-texture-limit` | A driconf entry for `cosmic-comp` | See [drirc](#drirc). |
| `0005-v3d-tfu-copy-for-blits-from-linear` | A blit from a linear image is prepared by the texture formatting unit, not by a CPU copy | `v3d` cannot sample a linear image, the scanout buffer is linear, and cosmic-comp blits from it for every blurred element. The CPU copy took about 10 ms at 1920×1080. See [What a COSMIC frame costs](pi-kms.md#what-a-cosmic-frame-costs). |

The first two act only on the hosts that need them.

## drirc

Mesa reads driver options per application from `/usr/share/drirc.d/`. Patch 0004 adds this for `v3d`:

```xml
<application name="cosmic-comp" executable="cosmic-comp">
    <option name="v3d_nonmsaa_texture_size_limit" value="true" />
</application>
```

At 4K, cosmic-comp's blur asks GL for a texture of 4140×2460. v3d limits textures to 4096 unless this option raises the limit to 7680; without it every frame failed and smithay rebuilt its swapchain each time. No COSMIC source is patched. A further option needs no patch: another file in `drirc.d` does it.

## v3d for the Raspberry Pi 5

The Pi 5's GPU (V3D 7.1) is driven by Mesa's `v3d` (GL) and `v3dv` (Vulkan). Neither needs LLVM.

**One device.** Raspberry Pi OS has two DRM devices, `vc4` for the display and `v3d` for rendering. LeandrOS reports `v3d` on both `card0` and the render node. Mesa supports this without change: the plain `v3d` screen has no display device attached, scanout buffers are allocated linear, and a v3d buffer handle is valid for `ADDFB2` on the same device.

**What Mesa requires of the kernel** (the real driver on the Pi and the test stub both meet it; see [V3D kernel rules](pi-kms.md#v3d-kernel-rules) and [the v3d backend](drm-kms.md#the-v3d-backend)):

1. The DRM driver name is exactly `v3d`; with any other name the loader takes the software driver.
2. `DRM_IOCTL_V3D_GET_PARAM` answers the identity registers; V3D 7.1 decodes as major 7, minor 1. If the kernel reports performance counters, the perfmon ioctls must work.
3. `CREATE_BO` accepts sizes that are not round: Mesa adds 64 bytes to textures (the TFU reads ahead) and 4 to buffers.
4. Sync objects, which `SUBMIT_CL` always passes.
5. `SUBMIT_CPU` for `v3dv` since Mesa 26.3.
6. `IN_FORMATS` offers `DRM_FORMAT_MOD_LINEAR`. The stride of a linear buffer is `width × bytes per pixel` without padding: 7680 for 1920 XRGB8888 pixels.

**wgpu.** wgpu's GLES backend cannot run on v3d (no storage buffers in vertex shaders), so `gpu-env` runs libcosmic clients on `v3dv`. It exports `V3D_WEBGPU_OVERRIDE=1`, with which `v3dv` reports the limits wgpu requires (`maxImageDimension2D` 8192); without it iced's wgpu falls back to 2048 and panics on larger surfaces.

## Software rendering

There is no llvmpipe. softpipe is kept so that a guest without host 3D can run headless tests; a COSMIC session on it needs an explicit opt-in. `kms_swrast` needs `card0`, because the render node refuses dumb buffers ([the two nodes](drm-kms.md#the-two-nodes)).

## Code and tests

| Place | Holds |
|---|---|
| [`leandros/mesa-leandros`](https://github.com/forain/leandros-apk/tree/main/leandros/mesa-leandros) | `APKBUILD` and patches |
| [`ports/mesa/`](../../ports/mesa) | Builds of libdrm, libffi and libwayland for the cross sysroot, `ssp_guard.c`, and the history of the former build in this repository ([`NOTES.md`](../../ports/mesa/NOTES.md)) |
| [`ports/gputests/`](../../ports/gputests) | `gpuprobe` (`caps`: capsets; `gl`: GBM and EGL as smithay uses them, exit 2 on a software renderer), `es31test`, `vkprobe`, `vkquery` |
| [`ports/gl-stack/`](../../ports/gl-stack) | The recipe for Rust programs linked dynamically against musl ([`NOTES.md`](../../ports/gl-stack/NOTES.md)) |
| `drmsmoke --arm-v3d` | The v3d UAPI of the stub |
