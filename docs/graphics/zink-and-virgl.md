# COSMIC on the GPU: Zink and virgl

cosmic-comp renders with GLES. In a virtual machine LeandrOS gives that GLES the host's GPU in one of two ways: Zink (OpenGL on Vulkan) over Venus, which is the default, or virgl (OpenGL passthrough), which is the fallback on hosts without Venus and the only GPU path on macOS. Neither needs a change to COSMIC or smithay.

| | Zink over Venus | virgl |
|---|---|---|
| Guest driver | Mesa `zink` and the Venus ICD | Mesa `virgl` |
| Host | virglrenderer `vkr`, host Vulkan (RADV, ANV) | virglrenderer `vrend`, host GL (radeonsi, iris, ANGLE) |
| QEMU device | `virtio-vga-gl` or `virtio-gpu-gl-pci` with `venus=on,blob=on,hostmem=4G` | `virtio-vga-gl` or `virtio-gpu-gl-pci` |
| Runner option | `--venus` (the default where possible) | `--virgl` (the default where the host has GL only) |
| Guest GL | GLES 3.2 | GLES 3.0 to 3.2, as the host allows |

At session start `/bin/gpu-env` tries Zink if the device offers Venus, then virgl, and checks each with `gpuprobe` (see [Graphics](README.md#gpu-only-rendering-policy)). It first unsets `GBM_ALWAYS_SOFTWARE`, `MESA_LOADER_DRIVER_OVERRIDE`, `GALLIUM_DRIVER` and `VK_ICD_FILENAMES`. Zink needs both the ICD manifest and `libvulkan.so.1`: without an ICD it fails, it does not fall back to software.

## Zink

smithay has no Vulkan renderer (its renderers are GLES, Glow, Pixman and a dummy), so "Vulkan for the compositor" means running its GLES renderer through Zink, which turns every draw into Venus work on the host's GPU.

Zink uses dumb buffers and 3D resources at once and renders into host memory. The kernel pieces it depends on are one resource-id space ([virtio-gpu.md](virtio-gpu.md#resource-ids)), per-open PRIME imports ([drm-kms.md](drm-kms.md#prime-and-dmabuf)) and zero-copy scanout of host blobs ([drm-kms.md](drm-kms.md#framebuffers-and-presenting)).

## virgl

`--virgl` selects Mesa's `virgl` driver: `kmscube` then reports a renderer such as `virgl (… radeonsi …)`. What it needs from the kernel:

- The 3D feature bits are checked one by one, because a device without Venus has no blob support.
- A default context is created at the first `EXECBUFFER` (`ctx_ensure()`), as Linux does; Mesa's virgl relies on it.
- `card0` reports `virtio_gpu` ([Driver identity](drm-kms.md#driver-identity)); with another name Mesa's loader takes the software driver.
- `VIRTGPU_RESOURCE_CREATE` gives real backing, and virgl framebuffers are presented with `SET_SCANOUT`.

### Host workaround: radeonsi's threaded context

On an AMD integrated GPU, a virgl session faulted the host's GPU in most boots (`[gfxhub] page fault`, then QEMU exits with "context is lost"). The fault is in the host's driver. The runner exports `GALLIUM_THREAD=0` to QEMU on Linux hosts whose render node is driven by `amdgpu`, unless the caller set the variable. Venus on the same host is not affected.

## The Mac path

Homebrew's QEMU has no virglrenderer and no `*-gl` devices. [`scripts/mac-qemu-gpu/build.sh`](../../scripts/mac-qemu-gpu/build.sh) builds a QEMU of its own (under its own prefix) with virglrenderer on ANGLE, which supplies the EGL and GLES that macOS lacks:

```
guest Mesa virgl → virtio-gpu-gl → virglrenderer 1.3.0 → libepoxy → ANGLE → Metal                      (default build: GLES 3.0)
                                                                          → Vulkan → MoltenVK → Metal  (--angle-vulkan: GLES 3.1)
```

The runner prefers the `--angle-vulkan` build (`~/.local/qemu-gpu-gles31` before `~/.local/qemu-gpu`), because wgpu, and with it every libcosmic client, needs GLES 3.1 with storage buffers. The display is `egl-headless` with the picture over VNC; the runner opens a Screen Sharing window.

Patches for this host, in [`scripts/mac-qemu-gpu/patches`](../../scripts/mac-qemu-gpu/patches) and in [`mesa-leandros`](https://github.com/forain/leandros-apk/tree/main/leandros/mesa-leandros):

| Patch | Fault it removes |
|---|---|
| ANGLE on Vulkan with MoltenVK (`angle-vulkan-moltenvk`) | ANGLE on MoltenVK stopped at ES 2.0 for want of `VK_EXT_provoking_vertex`; with the cap lifted it gives ES 3.1 with storage buffers |
| virglrenderer: integer vertex attributes on GLES hosts | Integer attributes fed float inputs, so wgpu text drew only the first glyph of each string |
| No triangle fans on GLES hosts (Mesa `0002` and virglrenderer) | MoltenVK draws only the first triangle of a fan, so half of each scissored clear was lost |
| EGL error code for robust access (Mesa `0001`) | wgpu got no context on a host without robust buffer access |
| virglrenderer: retire fences on context loss | A lost host context left every guest fence pending |
| macOS eventfd, libepoxy EGL on macOS, QEMU ANGLE display with BGRA readback | Bring-up; without the readback every frame was black |

Host behaviour that looks like a guest fault:

| Symptom | Cause and cure |
|---|---|
| Magenta windows | On this stack a texture that was never written reads as `#FF00FF`. A guest virgl context died, usually because an `EXECBUFFER` found no free descriptor ([Fences](drm-kms.md#fences)). |
| Frozen display after minutes of video | The Metal watchdog killed a command buffer that waited on a GPU-side event, and macOS then refuses the process for good. The runner exports `ANGLE_FEATURE_OVERRIDES_DISABLED=useVkEventForImageBarrier:useVkEventForBufferBarrier`, which removes those waits. The guest's [fence watchdog](virtio-gpu.md#fences-and-the-host-hang-watchdog) keeps the shell alive if it happens anyway. |
| Stalls of minutes | The host sleeps on battery. The runner holds `caffeinate -i -w <qemu pid>`; `LEANDROS_ALLOW_HOST_SLEEP=1` turns that off. |
| Seconds per keystroke in the greeter | An old disk image that still renders in software. The runner prints `STALE IMAGE` when the image is older than the last commit that changes its contents. |

Venus is not possible on a Mac with any QEMU today: UTM's virglrenderer fork fails the host's `vkCreateInstance`, and libkrun's Venus has no scanout.

## Measured results

| Configuration | Result |
|---|---|
| Zink, x86_64 KVM, AMD integrated GPU, 1920×1080 | 20 to 21 frames/s for the whole desktop; greeter keystroke 50 ms (median) |
| Zink, x86_64 KVM, Intel UHD 620 (ANV) | 23.4 frames/s; greeter keystroke 84 ms |
| virgl, x86_64 KVM, Intel UHD 620 (iris) | Greeter keystroke 54 ms |
| virgl, aarch64 HVF, Mac (ANGLE) | Greeter keystroke 36 ms |
| softpipe (opt-in only), the AMD host | About 2 frames/s; greeter keystroke 35.5 s |

Frame rates come from [`scripts/zinkbench.py`](../../scripts/zinkbench.py) (80 s after 40 s of settling, with `DRM_STATS = true`). A count of page flips is not a frame rate unless the frames reach the screen.

## Limits

- Some upstream COSMIC faults show on the GPU path (a use-after-free when cosmic-term exits, screencopy crashes of cosmic-workspaces under stress). COSMIC is patched only for approved corrections ([Desktop](../desktop/README.md#few-cosmic-source-patches)).
- On the Mac, the content area of Firefox sometimes stops painting in long video runs on aarch64; the cause is unknown.
- virgl contexts have the debug name `leandros-venus` whatever their capset.

## Code and tests

- [`ports/greetd/data/gpu-env`](../../ports/greetd/data/gpu-env), [`ports/gputests/gpuprobe.c`](../../ports/gputests/gpuprobe.c): choice and check of the renderer.
- [`scripts/run-qemu.sh`](../../scripts/run-qemu.sh): choice of the device, host workarounds. [`scripts/mac-qemu-gpu/`](../../scripts/mac-qemu-gpu): the Mac's QEMU.
- [`userland/drmsmoke`](../../userland/drmsmoke/src/main.rs), [`userland/venustest`](../../userland/venustest); suite `virgl`.

## See also

- [vulkan-venus.md](vulkan-venus.md), [mesa.md](mesa.md), [Running](../getting-started/running.md), [Desktop limitations](../desktop/limitations.md).
