# DRM and KMS

LeandrOS implements the Linux Direct Rendering Manager interface: mode setting, buffers, PRIME, fences and sync objects. Unmodified libdrm, Mesa, smithay (cosmic-comp) and `kmscube` drive the display through it. The same core serves virtio-gpu, the Intel laptop ([i915-kms.md](i915-kms.md)), the Raspberry Pi 5 ([pi-kms.md](pi-kms.md)), the NVIDIA backend ([PC hardware](../hardware/pc.md)) and the AMD backend ([Drivers](../hardware/drivers.md)).

## Parts

| Part | Place | Role |
|---|---|---|
| DRM server | [`servers/drm/src/lib.rs`](../../servers/drm/src/lib.rs) | Registers `/dev/dri/card0` and `/dev/dri/renderD128`; routes ioctl, read, poll and mmap |
| UAPI handler | [`drivers/src/drm_device_interface.rs`](../../drivers/src/drm_device_interface.rs) | The DRM and virtgpu ioctls, buffer lifetime, fences, sync objects, master, flip events |
| Object model | [`drivers/src/drm/`](../../drivers/src/drm/) | CRTCs, connectors, encoders, planes, properties, modes, legacy authentication, the CPU present path |
| Boot mode and EDID | [`drivers/src/kms.rs`](../../drivers/src/kms.rs) | Reads the EDID of the virtio-gpu device and sets the boot mode |
| Vblank core | [`drivers/src/drm_vblank.rs`](../../drivers/src/drm_vblank.rs) | Vblank counting, `WAIT_VBLANK`, vblank and sequence events |
| Backend seams | [`drivers/src/gpu_uapi.rs`](../../drivers/src/gpu_uapi.rs), [`drivers/src/gpu_kms.rs`](../../drivers/src/gpu_kms.rs) | Let a GPU driver own the driver ioctls and the scanout; pipes B and C |
| Limits per user | [`drivers/src/drm_quota.rs`](../../drivers/src/drm_quota.rs) | Page charge and object counts |
| sysfs connectors | [`servers/vfs/src/sysdrm.rs`](../../servers/vfs/src/sysdrm.rs) | `/sys/class/drm/card0-*` |

The DRM server is linked into the kernel, and its handler runs on the calling task's thread in the caller's address space (see [Servers](../servers/README.md)). No user memory is touched while a spinlock is held: arguments are copied in before the device lock is taken and results are copied out after it is dropped (see [Invariants](../kernel/invariants.md)).

libdrm finds the device through sysfs (`/sys/class/drm`, `/sys/dev/char/226:0`, a `uevent` with a bus identity) and real device numbers; see [VFS](../servers/vfs.md).

## The two nodes

The node rules are Linux's (`drm_ioctl_permit`).

| Node | Accepts |
|---|---|
| `/dev/dri/renderD128` | Only the ioctls marked for rendering: buffers of the GPU backends, PRIME, sync objects. Everything else is `EACCES`, including `CREATE_DUMB`, `ADDFB` and `GETRESOURCES`. |
| `/dev/dri/card0` | Everything; the ioctls that write the scanout need DRM master. |

A software renderer (Mesa's `kms_swrast`) therefore has to open `card0`; the login environment of a software desktop sets `COSMIC_RENDER_DEVICE=226:0`.

### Driver identity

`DRM_IOCTL_VERSION` reports `virtio_gpu` 0.1.0 on both nodes; Venus refuses a render node that says anything else at major 0. A registered GPU backend reports its own name (`i915`, `nouveau` 1.4.0, `v3d`), on both nodes.

## Mode setting

### Modes and EDID

Nothing about the display is hard-coded. On virtio-gpu the driver reads the EDID, checks header and checksum, and takes the preferred size and refresh rate from the first detailed timing. The EDID is fetched on first use and asked for again until the host has answered three times without a usable one.

`GETCONNECTOR` lists the native mode first (`PREFERRED|DRIVER`) and then the standard sizes that fit inside it, each at 60.000 Hz, with a physical size computed at 100 DPI. `cosmic-randr` changes of mode and scale work on both architectures.

### Objects and properties

virtio-gpu and the NVIDIA backend have one CRTC, connector, encoder, primary plane and cursor plane; backends with more outputs add CRTCs. Every object has its property tree (`OBJ_GETPROPERTIES`, `GETPROPERTY`, property blobs). Two rules come from the consumers:

- A RANGE, SIGNED_RANGE or OBJECT property never reports `count_values = 0`: drm-rs indexes the first two values unchecked.
- Both passes of the two-pass `GETPROPERTY` return the same counts.

Each plane has its own format list and an `IN_FORMATS` blob. `drm.testfmts=1` gives the primary plane one when no backend is registered.

### Legacy and atomic

| Interface | Ioctls |
|---|---|
| Legacy | `SETCRTC` (presents at once), `PAGE_FLIP`, `ADDFB`, `ADDFB2`, `RMFB`, `DIRTYFB`, `SETPLANE`, `OBJ_SETPROPERTY` |
| Atomic | `DRM_CLIENT_CAP_ATOMIC`, `DRM_IOCTL_MODE_ATOMIC` with `TEST_ONLY`, `ALLOW_MODESET`, `NONBLOCK`, `PAGE_FLIP_ASYNC` |

Atomic is the path compositors use. smithay drives a cursor plane only on atomic surfaces, so without atomic every pointer move was a full recomposite. The launchers set `COSMIC_DISABLE_OVERLAY_SCANOUT=1`, not `COSMIC_DISABLE_DIRECT_SCANOUT=1`: the second also turns off the cursor plane.

### Several CRTCs

The core serves up to three CRTCs (A, B, C; `possible_crtcs` bits 0 to 2; CRTC B has id 2). CRTC A is the backend's primary pipe. B and C are registered through [`gpu_kms`](../../drivers/src/gpu_kms.rs) as `KmsPipe` hooks (frame counter, flip, cursor, fenced flip, console restore) and one global `KmsPipes { check, apply }` modeset entry, because pipes share clocks and display buffer. A backend with one pipe answers as if the others did not exist.

| Rule | Detail |
|---|---|
| Check, then apply | `check` backs `TEST_ONLY` and must predict `apply`. |
| All or nothing | Out fences, every pipe's flip check and every pipe's event are taken before any modeset or flip is queued. A commit that fails releases them. A modeset that the hardware fails is taken back, with the pictures the pipes had. A failure after the flips are queued is not rolled back. |
| Refused | A plane on another pipe's CRTC, more than one connector per CRTC, an active CRTC without a connector or without a valid mode, eDP on CRTC B, a cursor image the display cannot show (`EINVAL` in the check). |
| Ownership | An extra pipe belongs to the open that committed to it. |
| Cursor | The cursor plane works on every pipe. A modeset clears it with the pipe, and the image is loaded again afterwards. |
| Connectors | `link-status` and `non-desktop` properties; EDIDs are served with all extension blocks. |
| Events | A flip event carries the CRTC id of its pipe. |

Backends with extra pipes: virtio-gpu (a second head in Venus mode), the laptop's external outputs ([i915-kms.md](i915-kms.md)) and the Pi 5's second HDMI output ([pi-kms.md](pi-kms.md)).

### VRR properties

The CRTC has `VRR_ENABLED` (0 or 1) and the connector the immutable `vrr_capable`. They exist because compositors probe them; no driver programs variable refresh. `vrr_capable` is 0 unless `drm.vrrsim=1` simulates a capable sink ([`edid_vrr.rs`](../../drivers/src/edid_vrr.rs) reads the range from the EDID, 48 to 144 Hz when it has none). `VRR_ENABLED` is stored and read back as Linux's core does.

### Vblank and sequences

[`drm_vblank.rs`](../../drivers/src/drm_vblank.rs) follows Linux's `drm_vblank.c`, per CRTC. References enable and disable the backend's vblank interrupt. A backend without an interrupt (virtio-gpu, NVIDIA, the fake i915 device) gets a 60 Hz timer. One with an interrupt falls back to polling every 2 ms when 1.5 frames pass without one, and counts from the clock while the hardware counter stands still, so the sequence never goes back.

| Ioctl | Behaviour |
|---|---|
| `WAIT_VBLANK` | Relative, absolute and `NEXTONMISS` waits; `EINTR` on a signal. `DRM_VBLANK_EVENT` queues an event (64 slots, 16 per open). |
| `CRTC_GET_SEQUENCE` | Reads the core counter. |
| `CRTC_QUEUE_SEQUENCE` | Delivers `DRM_EVENT_CRTC_SEQUENCE` (`RELATIVE`, `NEXT_ON_MISS`); a target already past is delivered at once. The vblank reference is dropped before the event reaches the program, or when the open closes. |

A wait for a vblank, a fence or a sync object ends when its process is to be frozen or stopped.

### Planes, the cursor and damage

- The cursor plane on virtio-gpu is driven through the cursor queue. QEMU accepts only 64×64 cursors, which `DRM_CAP_CURSOR_WIDTH/HEIGHT` report. A hardware cursor does not appear in a QMP `screendump`.
- Overlay planes use Linux's blend enum.
- `FB_DAMAGE_CLIPS` blobs limit a CPU present to the named rectangles. Bad clips are clamped or dropped, never an error: damage is a hint. smithay damages nearly the whole output while anything moves, so the gain is small.

### Framebuffers and presenting

`ADDFB2` is checked like Linux's `drm_gem_fb_size_check`: every plane of the format must fit its buffer, by the real buffer size. The format is recorded, and a commit or `SETPLANE` checks it against the plane's list. A framebuffer holds a reference on the buffer of every plane and ends with its open; `RMFB` of another open's framebuffer is refused. Removing a framebuffer that is on screen turns the scanout off first.

| Buffer | Present |
|---|---|
| Dumb or guest-backed | Copied into the console's resource and flushed. If the sizes differ the copy scales nearest-neighbour (`perform_software_scaling`). |
| Host blob or virgl 3D resource | Zero copy: the scanout is pointed at the resource (`SET_SCANOUT_BLOB` or `SET_SCANOUT`, then `RESOURCE_FLUSH`). |
| Backend buffer (i915, v3d, NVIDIA, AMD) | The backend's `gpu_kms` hooks. |

A compositor that flips at a steady rate into a black screen usually means that KMS accepted a framebuffer it cannot present.

### Page-flip events

A flip event is not delivered when the flip is submitted; a render loop would then spin. On virtio-gpu it is delivered when the fence of the present retires (seen on the GPU's completion interrupt), or by the 100 Hz `drm_tick` for commits without a fence and for fences not answered within 20 ms (`FLIP_FALLBACK_NS`, measured on the monotonic clock). Backends with a real vblank complete the event there. Events belong to the open that asked for them.

## Buffers

### Per-open state

Everything that Linux keeps per `drm_file` is kept per open file here, keyed by the VFS's cookie of the open (`open_id`), which is shared across `dup`, `fork` and `SCM_RIGHTS`: the virtio-gpu 3D context, buffer handles, framebuffers, sync objects, property blobs, fences and flip events. A compositor and its clients can therefore hold the device at the same time. Up to 256 GPU contexts exist.

A handle that belongs to another open looks like one that was never allocated. Another open gets its own handle by importing the dma-buf. A property blob ends with its open, and `DESTROYPROPBLOB` of another open's blob is `EPERM`.

### Limits per user

| Resource | Limit |
|---|---|
| Buffer pages (dumb, virgl, blob, v3d, the GEM objects of i915, amdgpu and nvidia in system memory, camera frame buffers) | Three quarters of memory; none with `CAP_SYS_RESOURCE` |
| Sync objects | 131072 |
| Framebuffers | 16384 |
| Property blobs | 16 MiB |
| Video memory of an NVIDIA card | Three quarters |

Above a limit the call fails with `ENOMEM`. Pages are charged to the user who created the buffer until they are free: a buffer that is still mapped when its last handle goes is freed and uncharged after the last unmapping.

### Buffer-object lifetime

A buffer is destroyed when its reference count reaches zero. References are held by every handle that names it, by every framebuffer, and by every exported dma-buf file (one per file, however many descriptors share it). The decrement and the removal from the object map happen under one lock acquisition, and the teardown exists only inside the zero branch, so no caller can release twice. An underflow logs `[DRM] bo refcount underflow` and frees nothing. New buffers are zeroed.

### PRIME and dmabuf

`PRIME_HANDLE_TO_FD` exports a buffer as a file without a name; `PRIME_FD_TO_HANDLE` gives the importing open a handle of its own, one per object and open. Both, and the sync-file calls of sync objects, need a DRM descriptor: `ENOTTY` for another file, `EBADF` for a closed one. `DRM_CAP_PRIME` is reported, so GBM takes the DRIimage path. Venus blob buffers export the same way.

### Fences

- `EXECBUFFER` with `FENCE_FD_OUT` creates an eventfd that is signalled when the host retires the fence. The descriptor is reserved before the submission; without a free descriptor nothing is submitted and `fence_fd` is -1, as on Linux. Mesa's virgl then drops the command stream and the context dies, so clients need descriptor headroom (`RLIMIT_NOFILE` is 1024 by default).
- Every buffer keeps its last fence, attached from `EXECBUFFER`'s buffer list; `VIRTGPU_WAIT` waits on the fence of the buffer it names. An unknown handle fails the submission with `ENOENT` before the device is touched.
- Retirement is a lock-free floor. A fence that retires out of order signals when the floor passes it: late, never early. After a CPU wait on a fence the kernel signals every out-fence the floor has passed.
- `OUT_FENCE_PTR` of an atomic commit is per CRTC with Linux's semantics: the descriptor is installed only after a successful commit, a bad pointer is `EFAULT` before the commit, `TEST_ONLY` stores -1, duplicate pointers are `EINVAL`, a full table is `ENOMEM`. The fence signals with the flip event.
- `IN_FENCE_FD` with `NONBLOCK` returns at once; the backend's flip worker waits for the fence, without a timeout, and then arms the flip. A second commit meanwhile is `EBUSY`. `RMFB` and the hand-over to the console cancel the wait. `TEST_ONLY` never waits.

`/proc/pollfds` shows the fence floor, the out-fence queue, the waiter counts and the last fence of every open context.

### Sync objects

`DRM_IOCTL_SYNCOBJ_*` (create, destroy, handle and fd conversion, wait, reset, signal, the timeline variants, query, transfer, eventfd) are implemented with real fences and the errno values Mesa branches on (`ETIME`, `ENOENT`, `EINVAL`). `syncobj_core` models a payload as Linux's fence chain.

Sync files are eventfds signalled when the fence retires: `SYNCOBJ_HANDLE_TO_FD` and `FD_TO_HANDLE` with the sync-file flags, `DMA_BUF_IOCTL_EXPORT_SYNC_FILE` and `IMPORT_SYNC_FILE` (implicit sync), `DMA_BUF_IOCTL_SYNC`, `SYNC_IOC_MERGE` and `SYNC_IOC_FILE_INFO`. They are offered when a GPU backend is registered or with `drm.syncfile=1`.

## DRM master, one per VT

Master decides who may write the shared scanout. The gated ioctls are exactly those that reach a write of the scanout: `SETCRTC`, `PAGE_FLIP`, `ATOMIC`, `DIRTYFB` and the private codes `0x1001`, `0x1004` and `0x1005`. A non-master gets `EACCES` before the dispatch, so a refused call cannot claim the scanout. Render ioctls are not gated.

- A grant belongs to an open of `card0` and to the VT that was on screen when it was made. There is one grant per VT (`MASTER_BY_VT`).
- A grant is in force only while its VT is in the foreground. This is derived from the active VT, not written at a switch, so a switch cannot race a present, and switching back needs no new `SET_MASTER`.
- An open that dropped master does not get it back by presenting.
- Legacy authentication (`GET_MAGIC`, `AUTH_MAGIC`) is answered.

cosmic-comp drops and retakes master itself at every switch. See [TTY and VT](../servers/tty-and-vt.md) and [console.md](console.md#sharing-the-scanout-with-drm-clients).

## sysfs view of the connectors

`/sys/class/drm/card0-<TYPE>-<n>/{status,enabled,modes,dpms,edid}` come from the same state that `GETCONNECTOR` answers; the same directories exist under `/sys/devices/.../drm/card0/`. `edid` returns the bytes of the `EDID` blob property. The overlay claims only the `card0-*` paths. The rest of the tree (`/sys/class/drm`, `/sys/dev/char/226:*`, the PCI directory with `device`, `driver`, `irq`, `resource` and `modalias`) is served by [sysfs](../servers/vfs.md#synthetic-sys).

A change of connection or modes sends a DRM `change` uevent: evdev writes `change card0 drm` to `/dev/input/hotplug`, and the libudev shim reports it as a `card0` record with `HOTPLUG=1`.

## GPU backends

### `gpu_uapi` and `gpu_kms`

Two seams let a driver in another crate, or a module, own what the DRM server would answer itself.

| Seam | The backend owns |
|---|---|
| `gpu_uapi` | Driver name, the driver-private ioctls, `GEM_CLOSE`, mmap, PRIME, teardown of an open, buffer sizes (`bo_size`), the PCI identity in sysfs |
| `gpu_kms` | Scanout of its framebuffers: wrap a handle in a framebuffer, present it, destroy it; optionally pipes B and C |

The core's connector, CRTC and planes, the atomic properties, flip events, master and the hand-over to the console are reused. A backend without a vblank gets flip events from a 60 Hz timer. Ioctl structures may be larger or smaller than the kernel's, as in Linux.

### The i915 backend

The laptop's Intel GPU is driven by `drivers/src/i915/`: the i915 UAPI for Mesa's iris and ANV, and KMS for the panel and, as an option, the external outputs. See [i915-kms.md](i915-kms.md).

### The v3d backend

On a Raspberry Pi 5 the v3d UAPI is backed by the real driver in `drivers/src/v3d/` (see [pi-kms.md](pi-kms.md#v3d-kernel-rules) and [Raspberry Pi 5](../hardware/raspberry-pi-5.md#v3d-gpu)). `ADDFB2` takes a v3d handle directly and [`v3d_scanout.rs`](../../drivers/src/v3d_scanout.rs) shows it.

Everywhere else a stub answers the UAPI, so that the decoding can be tested under QEMU, which models no V3D: `GET_PARAM` (a fixed V3D 7.1 identity), `CREATE_BO`, `MMAP_BO`, `GET_BO_OFFSET`, `WAIT_BO`, `GEM_CLOSE`, and the decoding of `SUBMIT_CL` (buffer list, in-sync, a fence that retires 10 ms later). It executes nothing; `SUBMIT_TFU`, `SUBMIT_CSD` and `PERFMON_*` are `ENOSYS`.

The v3d ioctl numbers are the same as virtgpu's, so the stub is switched on with `DRM_IOCTL_SET_CLIENT_CAP`, private capability `0x10000003`. That changes the identity of both nodes for every client, so it needs `CAP_SYS_ADMIN`; the open that armed it may disarm it. The default is off. `drmsmoke --arm-v3d` and `--disarm-v3d` use it.

## LeandrOS-private ioctls

| Code | Purpose |
|---|---|
| `0x1001`–`0x1007` | The original DOOM path: set mode, create framebuffer, flip, mmap |
| `0x1008` | GPU interrupt census |
| `0x1009` | Root only: how long the control queue spins before it parks |
| `0x100B` | Root only: fake a hot-plug event |

Private `GETPARAM`s give diagnostic counters. `DRM_STATS` (off by default) prints `[DRMSTAT]` damage counters.

## Limits

- Software scaling is nearest-neighbour only.
- A multi-CRTC commit is not rolled back after its flips are queued.
- An `EXECBUFFER` that finds no free descriptor for its out-fence kills a virgl client's context, as on Linux.
- Variable refresh is not programmed.

## Design decisions

| Decision | Why | Alternative dropped |
|---|---|---|
| The interface is Linux's UAPI, in `drm_device_interface.rs` | Only Linux's ioctls are of use to libdrm and Mesa | The older `drm_driver.rs`, which has a wire format and command numbers of its own |
| Request codes are computed from direction, type, number and structure size | Codes copied by hand were wrong more than once | Constants written down |
| Arguments are copied before the device lock and results after it | A page fault under a spinlock stops the machine | Reading user memory under the lock |
| State is kept per open, keyed by the VFS's cookie | It matches Linux's `drm_file` and survives descriptor passing | State per process; scanning descriptor tables |
| Master gates exactly the calls that write the scanout | A list kept by hand once missed `MODE_ATOMIC` | A list of ioctl numbers |
| Flip events come with the fence, the tick is the fallback | A steady rate, and no CPU use when idle | Delivery at submission |
| Bad damage clips are clamped | A hint must not stall the compositor | Failing the commit |
| The device has a bus identity in sysfs and real device numbers | libdrm builds `/sys/dev/char/226:0` from `st_rdev` and drops a card without a bus | Answering from the ioctls only |

## Tests

| Test | Covers |
|---|---|
| [`userland/drmsmoke`](../../userland/drmsmoke/src/main.rs) | Raw ioctls on `card0`: atomic commit, console hand-over, flip timing and fences, framebuffer lifetime, PRIME, master, limits per user, property blobs, vblank and sequences, VRR (`--vrr`), formats (`--fmts`). `--list` names the cases. KMS cases report SKIP when a compositor holds master. `--crtc2`, `--crtc3`, `--multi`, `--both`, `--mirror` cover several CRTCs; `--hotplug [--fake]` and `--hotplug-sim` hot-plug; `--hold` leaves a frame on screen. |
| [`userland/venustest`](../../userland/venustest) | Per-open handles, dmabuf and blob lifetime, import across opens |
| [`userland/vttest`](../../userland/vttest) | `master_per_vt` and arbitration between VTs |
| [`userland/idletest`](../../userland/idletest) | Flip delivery does not busy-loop |
| `drivers/uapi-tests` (host) | Quota, sync-object and sync-file semantics |

## See also

- [virtio-gpu.md](virtio-gpu.md), [console.md](console.md), [zink-and-virgl.md](zink-and-virgl.md).
