# Graphics

LeandrOS drives displays through a Linux-compatible DRM/KMS interface in the kernel. Unmodified Mesa, smithay and COSMIC run on it. The desktop always renders on a GPU: the host's GPU in a virtual machine (through Venus or virgl), and the machine's own on the Intel laptop, the Raspberry Pi 5 and a PC with an NVIDIA card.

```
 cosmic-comp, kmscube, Vulkan clients                    (unmodified userspace)
        │  GLES / EGL / GBM                │ Vulkan
        ▼                                  ▼
 Mesa: zink · virgl · iris · v3d · softpipe      Venus, ANV, v3dv, NVK, RADV
        │  libdrm ioctls on /dev/dri/card0 and /dev/dri/renderD128
        ▼
 DRM server (servers/drm) and DRM/KMS core (drivers/src/drm_device_interface.rs, drivers/src/drm/)
        │
        ▼
 virtio-gpu  ·  i915  ·  v3d and pi_kms  ·  nouveau-compatible NVIDIA backend
```

The framebuffer console shares the scanout with the DRM clients and yields it to the one that presents ([console.md](console.md)).

## Pages

| Page | Topic |
|---|---|
| [drm-kms.md](drm-kms.md) | The DRM/KMS interface: nodes, modes, atomic commits, several CRTCs, vblank, buffers, PRIME, fences, sync objects, limits, DRM master, backends |
| [virtio-gpu.md](virtio-gpu.md) | The virtio-gpu driver: control queue, interrupts, fences and the host-hang watchdog, blobs |
| [vulkan-venus.md](vulkan-venus.md) | Vulkan in a virtual machine through Venus |
| [zink-and-virgl.md](zink-and-virgl.md) | COSMIC on Zink and on virgl, the Mac's GPU path, host workarounds, measured results |
| [mesa.md](mesa.md) | The Mesa packages, their patches, driconf, and what v3d requires |
| [i915-kms.md](i915-kms.md) | The Intel laptop's display driver: panel, tiling, external outputs, options |
| [pi-kms.md](pi-kms.md) | The Raspberry Pi 5's display driver (`pi.kms`), the V3D kernel rules, and what a COSMIC frame costs there |
| [v4l2-hevc.md](v4l2-hevc.md) | The V4L2 memory-to-memory framework and the Pi 5's HEVC decoder |
| [console.md](console.md) | The framebuffer console |

## GPU-only rendering policy

The desktop renders on a GPU, and a software-rendered COSMIC is never a silent fallback. The answer to a slow software path is a working GPU path, not a patch to userland. COSMIC's performance is measured on the GPU path only. See [design principles](../overview/design-principles.md).

**Host side.** [`scripts/run-qemu.sh`](../../scripts/run-qemu.sh) picks the GPU device by probing the QEMU binary it is about to run, never by the name of the operating system.

| Option | Device |
|---|---|
| `--gpu auto` (default) | Venus where QEMU has a `venus=` property and the host has a render node; else virgl where the host has GL; else none |
| `--venus`, `--venus-headless` | Venus (which also carries virgl) |
| `--virgl` | virgl |
| `--no-gpu` | Plain virtio-gpu |

**Guest side.** Every launcher of a compositor sources [`/bin/gpu-env`](../../ports/greetd/data/gpu-env). It tries the renderers that fit the device and checks each one by having `/bin/gpuprobe` ([`gpuprobe.c`](../../ports/gputests/gpuprobe.c)) create a GBM and EGL context as smithay does and read `GL_RENDERER` back.

| DRM device | Renderers tried |
|---|---|
| virtio-gpu | Zink over Venus, then virgl |
| NVIDIA (`nouveau`) | Zink over NVK |
| Intel (`i915`) | `iris` |
| Raspberry Pi 5 (`v3d`) | `v3d` |

If no hardware renderer comes up, the result is `refused`: the greeter exits with 78, init prints a `NO GPU RENDERER` banner and stops respawning it, and the serial login still works. Software rendering (softpipe) is used only when asked for, and then with a banner:

- `LEANDROS_RENDERER=software` in the environment,
- `/etc/leandros/renderer` containing `software`, or
- the file `/etc/leandros/allow-software-render`.

`LEANDROS_RENDERER=zink|iris|virgl` forces one path, which is still checked.

**COSMIC's clients** are built with libcosmic's `wgpu` feature. `gpu-env` sets `ICED_BACKEND=wgpu` and fixes `WGPU_BACKEND` to the checked path (Vulkan on Venus and v3d, GLES on virgl and iris), so a client that cannot get the GPU fails visibly. Two exceptions:

- The panel applets use iced's tiny-skia renderer. They are clients of cosmic-panel's embedded Wayland server, which offers dmabuf only under conditions the applets do not meet (see [Session](../desktop/session.md#the-panel-and-its-applets)).
- On a virgl host whose GL is too old for wgpu (below GLES 3.1, or no storage buffers) clients fall back to tiny-skia, with a banner.

Compositing is always on the GPU.

## Render paths by machine

| Machine | Default path | Notes |
|---|---|---|
| Linux host, AMD or Intel GPU, x86_64 KVM or aarch64 TCG | Venus, Zink on top | Intel hosts need `vulkan-intel` for Venus; else virgl |
| Mac with the QEMU of `scripts/mac-qemu-gpu/build.sh --angle-vulkan`, aarch64 HVF | virgl over ANGLE and MoltenVK | Guest GLES 3.1, so wgpu works; see [the Mac path](zink-and-virgl.md#the-mac-path) |
| Mac with Homebrew's QEMU | none | No virglrenderer: COSMIC is refused, serial login only |
| HP EliteBook 840 G5 (Intel UHD 620) | Native `i915`: `iris` and ANV | [i915-kms.md](i915-kms.md) |
| Raspberry Pi 5 (V3D 7.1) | Native `v3d` and `v3dv`, zero-copy scanout by the HVS | Up to 4K at 30 Hz with `pi.kms=2`; [pi-kms.md](pi-kms.md) |
| PC with an NVIDIA RTX 3070 | NVK on a nouveau-compatible UAPI, Zink on top | [PC hardware](../hardware/pc.md) |

## See also

- [Audio](../audio.md) and [Input](../input.md).
- [TTY and VT](../servers/tty-and-vt.md): virtual terminals decide who may present.
- [Desktop](../desktop/README.md), [Running](../getting-started/running.md).
- [K4 DRM design record](../design/k4-drm-design.md).
