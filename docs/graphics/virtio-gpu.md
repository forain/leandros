# virtio-gpu driver

[`drivers/src/virtio_gpu.rs`](../../drivers/src/virtio_gpu.rs) implements the virtio-gpu 2D and 3D protocol over modern virtio-PCI: virgl contexts, Venus contexts, blob resources mapped through the host-visible memory window, and the cursor queue. Its control queue is asynchronous and completes by interrupt on both architectures. It is the GPU of every QEMU run.

## What it implements

- virtio-PCI capabilities (common, notify, ISR, device configuration, shared memory) with 64-bit BARs.
- Two virtqueues: control and cursor. There is no event queue, so display changes on the host are not noticed.
- Features `VIRGL`, `EDID`, `RESOURCE_BLOB` and `CONTEXT_INIT`, each checked separately: `virtio-vga-gl` without Venus offers `VIRGL` and `CONTEXT_INIT` but not `RESOURCE_BLOB`.
- 2D and 3D resources, transfers, backing, scanout and flush, `SET_SCANOUT_BLOB`, contexts, `SUBMIT_3D`, capsets, and blob create, map and unmap. Command numbers are those of upstream `virtio_gpu.h`.
- For userspace, the virtgpu ioctls of the DRM layer: `VIRTGPU_GETPARAM`, `GET_CAPS`, `CONTEXT_INIT`, `RESOURCE_CREATE`, `RESOURCE_CREATE_BLOB`, `RESOURCE_INFO`, `MAP`, `TRANSFER_TO_HOST`, `TRANSFER_FROM_HOST`, `EXECBUFFER`, `WAIT`. See [drm-kms.md](drm-kms.md).
- After a suspend to RAM the device is set up again and the resources with guest memory are created again. 3D contexts are lost to their owners.

A host without a feature gets an explicit refusal (for example `GET_CAPS` is `EINVAL`), never an empty answer.

## How it works

### Asynchronous control queue

Presents, transfers, `SUBMIT_3D` and context attach and detach only pay for the enqueue. Completions are taken from the used ring by the head of the descriptor chain, because QEMU answers fenced commands out of order. They are reaped from three places:

1. the next submission;
2. the 100 Hz tick (`ctrlq_tick`), which only tries the device lock and never allocates;
3. the completion interrupt: MSI-X on x86_64 (`virtio_gpu_msix_isr`), INTx through a GIC SPI on aarch64 (`virtio_gpu_intx_isr`).

The interrupt is what makes this fast: with the tick alone the desktop was slower than with synchronous commands.

On aarch64 the INTx handler reads the ISR status byte first, which takes the level line down. The GPU shares its line with other virtio functions, so every virtio-PCI function that the kernel polls sets the INTx-disable bit. After 1024 deliveries in a row without a GPU condition the line is masked and the driver polls.

Commands that need an answer (`GET_CAPSET`, `RESOURCE_CREATE_*`, `MAP_BLOB`, `CTX_CREATE`) wait for it; they occur at session start. The waiter enqueues under the device lock, drops the lock for the wait, spins for 200 µs (`CTRLQ_SPIN_BEFORE_PARK_US`, settable by the root-only ioctl `0x1009`) and then parks. The interrupt handler wakes waiting CPUs by IPI.

### Fences and the host-hang watchdog

Every fenced chain has a fence id. Retirement is published as a lock-free floor, which the DRM layer uses for out-fences, `VIRTGPU_WAIT` and flip events. `EXECBUFFER` fences signal when the host has really finished.

- **Timelines per context.** A fence of a Venus submit on a context ring is numbered `ctx << 40 | seq` and has its own floor, so a stalled context holds back only itself. Other fences are on one common timeline.
- **No wait for the tick.** When the interrupt handler cannot take the device lock, the work is done when the lock is released. A fence that retires ahead of an older one is recorded in a lock-free table that grows in chunks of 1024, so the DRM layer can retire it at once. Above 65536 pending fences new fenced work gets `EAGAIN`.
- **Host hang.** If the host answers no fence for 10 s, the pending fences are written off and `[GPU] HOST GPU HUNG` is logged. Waits return and submissions fail fast; newer fences are written off after 1 s; the first real answer ends the condition. A host whose GL context is lost stops retiring fences for good, which is why this exists. The host-side cure is `virglrenderer-1.3.0-retire-fences-on-context-loss.patch` in [`scripts/mac-qemu-gpu/patches`](../../scripts/mac-qemu-gpu/patches).
- **Stuck context.** If one timeline gets no answer for 60 s while the host answers others, its context is marked LOST: its submits fail with `ECANCELED` and its fences stay pending until the host answers. Signalling them early would let a client reuse a buffer the host still uses.
- **Destroyed context.** The driver drains for up to 200 ms before `CTX_DESTROY`. Fences still pending then outlive the context and stay pending until the host answers (`[GPU] orphaned chain answered, reclaimed`).

`/proc/drm/fence_stats` reports the completion path:

| Fields | Meaning |
|---|---|
| `isr_lock_lost`, `unlock_drains`, `task_reap_events` | How completions were reaped |
| `hook_lat_us`, `hol_us` | Histograms: time from retirement to the fence hook, and time a fence waited behind an older one |
| `ahead_n`, `ahead_peak`, `ahead_growths`, `ahead_cap`, `submit_refused` | The table of fences retired ahead |
| `tl_fences`, `ctx_orphans`, `ctx_orphaned_total`, `chains_reclaimed` | Context timelines and orphans |
| `written_off`, `ctx_lost`, `hangs`, `hung_now` | The watchdog |

`/proc/drm/fence_hold` is a root-only switch for tests. The kernel releases a hold by itself after 2 s.

| Value | Effect |
|---|---|
| 1, 0 | Park the host's fence retirements; apply them |
| 3 | Park only the first fence that retires |
| 4 | Park only the first fence of a context timeline, and shorten the stuck-timeline limit to 10 s |
| 5 | The host never answers the first ringed fence |
| 6 | As 5, and the answer is replayed when the hold ends |
| 7 | As 4, and no answer counts as a sign of life from the host |

### Resource ids

Dumb buffers, virgl 3D resources and blobs take their host resource id from one counter (`alloc_resource_id()`), which never reuses an id. Deriving ids from handles made two objects share a host resource once. Context ids 1 to 256 are reused, lowest first, after `CTX_DESTROY` is answered.

`VIRTGPU_RESOURCE_CREATE` allocates guest backing, passes the caller's parameters (target, bind, depth, array size, levels, samples, flags), attaches the backing and the creator's context, and registers the buffer so that PRIME, `MAP_DUMB` and `ADDFB2` find it.

### Blob resources and the host-visible window

A `HOST3D` blob lives in host memory. The guest asks with `RESOURCE_MAP_BLOB` to have it placed at an offset of the guest's choosing inside the device's shared-memory region (`shmid` 1), and then maps that range.

- Offsets are allocated first-fit in units of 64 KiB, which suits every host page size.
- The window is as large as the device says (4 GiB with `hostmem=4G`); one request is at most 64 MiB.
- Only the parts in use are mapped. Mapping the whole window at probe would exhaust the page tables.
- The first mapping of a blob holds the object.
- Cacheability follows the host: the answer to `RESOURCE_MAP_BLOB` names a cache type, and a blob that the host marks write-combining or uncached is mapped write-combining (`PageFlags::WRITECOMBINE`). A cached mapping of such memory can serve stale data under KVM; TCG does not show it. `WRITECOMBINE` is not `NOCACHE`, which on aarch64 is device memory and faults on unaligned access.
- Device mappings are shared across `fork`, not copied. See [Memory](../kernel/memory.md).

### Cursor queue

The cursor queue carries `UPDATE_CURSOR` and `MOVE_CURSOR` as single descriptors without an answer and without interrupts, so it cannot stall anything.

### Presents

A host blob or a virgl 3D resource is presented with `SET_SCANOUT_BLOB` or `SET_SCANOUT` and `RESOURCE_FLUSH`, never with a 2D transfer, which would put the guest's stale pages over the picture the host rendered.

### One device, one console: `virtio-vga-gl`

On x86_64, OVMF and Limine need VGA registers for a GOP framebuffer, which `virtio-gpu-gl-pci` lacks. `virtio-vga-gl` is virtio-vga with a virglrenderer context and takes `venus=on`, `blob=on` and `hostmem=` like `virtio-gpu-gl-pci`, so one device serves both and `-vga none` stays. With a second VGA device there are two display consoles, and the window, VNC and `screendump` show the one that the compositor does not use. The runner probes for `virtio-vga-gl` before `virtio-vga`. aarch64 uses `virtio-gpu-pci` or `virtio-gpu-gl-pci`.

## Limitations and open work

- Waits for an answer, KMS initialisation, the boot console and waits on a full ring still hold the device lock in places.
- The interrupt goes to the boot CPU only. MSI on aarch64 is untried.
- There is no event queue.
- A `SUBMIT_3D` with a ring index whose stream the host refuses is never completed by QEMU; its fence stays pending until the watchdog writes it off. Mesa's streams are valid and do not meet this. The ring index must not be refused or rewritten: Mesa sets it on every submit.

## Code and tests

- [`drivers/src/virtio_gpu.rs`](../../drivers/src/virtio_gpu.rs), [`drivers/src/irq.rs`](../../drivers/src/irq.rs), [`drivers/src/pci.rs`](../../drivers/src/pci.rs).
- [`userland/drmsmoke`](../../userland/drmsmoke/src/main.rs): `GPU_IRQ_ARMED`, `GPU_IRQ_COMPLETIONS_COUNTED`, `FLIP_EVENT_DELIVERED_ON_FENCE`, `SYNC_CMD_PARKED`, `GPU_IRQ_NO_TIMEOUTS`, `INTX_NOT_STORMING`, from kernel counters.
- [`userland/venustest`](../../userland/venustest): capsets, contexts, blobs, mapping, scanout, the watchdog cases.
- `suspendtest --s3`: two sleeps in one boot.
- [`scripts/zinkbench.py`](../../scripts/zinkbench.py) and [`scripts/gpuirqbench.py`](../../scripts/gpuirqbench.py): frame rate of the desktop and a census of the control queue (they need `DRM_STATS = true`).

## See also

- [vulkan-venus.md](vulkan-venus.md), [zink-and-virgl.md](zink-and-virgl.md).
- [x86_64](../kernel/arch-x86_64.md) (MSI-X, PAT), [aarch64](../kernel/arch-aarch64.md) (GIC), [Virtual machines](../hardware/virtual-machines.md).
