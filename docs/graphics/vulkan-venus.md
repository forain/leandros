# Vulkan through Venus

Vulkan in the guest reaches the host's GPU through Mesa's Venus driver. It writes the Vulkan calls into virtio-gpu command streams, and the host's virglrenderer (`vkr`) replays them on the host's Vulkan driver. Venus works on a Linux host with stock QEMU and virglrenderer, and it carries the default desktop path, Zink ([zink-and-virgl.md](zink-and-virgl.md)).

```
Vulkan client → Mesa Venus ICD (libvulkan_virtio.so) → DRM_IOCTL_VIRTGPU_EXECBUFFER on the render node
  → virtio-gpu control queue → virglrenderer vkr → host Vulkan driver
```

## Running it

`scripts/run-qemu.sh` chooses Venus by itself where the host can do it ([Graphics](README.md#gpu-only-rendering-policy)). The device is:

```
-device virtio-gpu-gl-pci,venus=on,blob=on,hostmem=4G -display egl-headless
```

On x86_64 it is `virtio-vga-gl` with the same properties, so that the firmware has a framebuffer on the same device ([virtio-gpu.md](virtio-gpu.md#one-device-one-console-virtio-vga-gl)).

| Option | Effect |
|---|---|
| `--venus` | Force Venus. A `gtk,gl=on` window where the host has a display server, `egl-headless` otherwise. |
| `--venus-headless` | Force Venus offscreen. |
| `LEANDROS_VENUS_DISPLAY=<display>` | The `-display` argument to use. |

- `venus=on` needs a display backend with OpenGL, and `blob` and `hostmem`.
- `-nographic` overrides `-display`, so the runner refuses it together with Venus.
- Do not measure performance through `gtk,gl=on`; it stalls.
- Once GL scanout is in use, QMP `screendump` answers "no surface". Take pictures over VNC with a client connected.

Venus needs a Linux host: upstream virglrenderer's Venus renderer depends on memfd, eventfd, udmabuf and the render server. On macOS the GPU path is virgl ([the Mac path](zink-and-virgl.md#the-mac-path)).

## What the kernel provides for it

| Requirement | Where |
|---|---|
| The Venus capset from the host (`VIRTGPU_GET_CAPS`, capset 4). On a host without Venus the ioctl is `EINVAL`. | [virtio-gpu.md](virtio-gpu.md) |
| A render node that libdrm finds (`DRM_NODE_RENDER`, `/dev/dri` can be opened) and that reports `virtio_gpu` at major 0. Venus never opens `card0`. | [Driver identity](drm-kms.md#driver-identity) |
| A 3D context per open file. | [Per-open state](drm-kms.md#per-open-state) |
| `VIRTGPU_GETPARAM` writes through the pointer in `value`, as Linux does. | |
| `HOST3D` blobs mapped through the host-visible window, with the cacheability the host asks for. Mesa's command ring and its fence feedback live in such blobs. | [Blob resources](virtio-gpu.md#blob-resources-and-the-host-visible-window) |
| `CTX_ATTACH_RESOURCE`, and a `ring_idx` that is checked against the number of rings of the context. | |
| A fence per buffer; `VIRTGPU_WAIT` waits for the buffer it names. | [Fences](drm-kms.md#fences) |
| Sleeps that never return early: Mesa's ring watchdog aborts the process otherwise. | [Time](../kernel/time.md) |

## The guest's Vulkan stack

The Venus ICD (`libvulkan_virtio.so`, manifest `virtio_icd.<arch>.json`) comes from the same Mesa packages as the gallium drivers ([mesa.md](mesa.md)). The Khronos loader `libvulkan.so.1` is in the image because Zink finds an ICD in no other way.

Inside the guest Venus reports `VK_EXT_external_memory_host = no`, so Mesa's window-system code copies software-presented images by itself; `MESA_VK_WSI_DEBUG=sw` needs no `noshm`.

## Tests

| Test | Covers |
|---|---|
| [`userland/venustest`](../../userland/venustest) | The transport: a capset filled by the host, contexts and handles per open, buffer lists, lifetime of dma-bufs and blobs across `close`, PRIME import of a blob into another open, `SET_SCANOUT_BLOB` of a host buffer, the fence watchdog. It needs a Venus host; elsewhere most phases fail, they do not skip. |
| `vkwl` ([`ports/vkwl-test`](../../ports/vkwl-test)), suite `vkwl` (`vkwltest.py`, x86_64 with `--venus`) | A Vulkan Wayland client presents to cosmic-comp; the test counts the compositor's frame callbacks. |
| Suite `vkwlload` | 900 frames of `vkwl` with `/proc/drm/fence_stats` before and after. |
| `vkprobe`, `vkquery` ([`ports/gputests`](../../ports/gputests)) | List the Vulkan devices and their properties. |

## Limits

- No Venus on macOS hosts.
- A stream with a ring index that the host refuses is never completed ([virtio-gpu.md](virtio-gpu.md#limitations-and-open-work)).

## Why Venus

It is the only Vulkan passthrough that QEMU offers with stock virglrenderer and no host patches. QEMU's rutabaga device never sets the Venus capset bit, so gfxstream is no substitute.
