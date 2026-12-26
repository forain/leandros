# Raspberry Pi 5 display (pi_kms) and V3D kernel details

On a Pi 5 the display pipeline is the HVS (hardware video scaler, which composes display lists), two pixelvalves, and two HDMI encoders. `drivers/src/pi_kms/` is LeandrOS's driver for it; the V3D 3D engine behind Mesa's `v3d` and `v3dv` is a separate driver (`drivers/src/v3d/`). This page covers the display driver, its knobs, and the V3D kernel rules that matter to userspace. The general DRM contract is in [drm-kms.md](drm-kms.md), the Mesa side in [mesa.md](mesa.md#v3d-for-the-raspberry-pi-5) and the board in [Raspberry Pi 5](../hardware/raspberry-pi-5.md).

## Overview

| Piece | Where | Role |
|---|---|---|
| `pi_kms` | [`drivers/src/pi_kms/`](../../drivers/src/pi_kms/mod.rs) | HVS display lists, pixelvalve vblank, HDMI modesets, hot-plug, CRTC B, overlay and cursor planes |
| scanout glue | [`drivers/src/v3d_scanout.rs`](../../drivers/src/v3d_scanout.rs) | Registers the pipes with the DRM core (`KmsModesetA` for CRTC A, `KmsPipe` for CRTC B) and keeps the older copy paths as fallback |
| V3D driver | [`drivers/src/v3d/`](../../drivers/src/v3d/mod.rs) | Submit queue, per-client MMU contexts, IRQ; the UAPI side is in `drm_device_interface.rs` |
| VA placement | [`drivers/src/v3d_va_core.rs`](../../drivers/src/v3d_va_core.rs) | First-fit placement of BOs in the GPU address window |

## The display driver

### Levels: `pi.kms=`

`pi.kms` on the kernel command line selects how much of the display the kernel owns. **The default is 0 (off)**: the firmware framebuffer or the older HVS flip path of `v3d_scanout` is used and nothing in this page applies.

| Level | What the kernel does |
|---|---|
| `pi.kms=1` (adopt) | Keeps the firmware's timing, PHY, pixelvalve and clocks exactly as booted (the monitor cannot lose sync) and takes over HVS channel 0's display list. A flip writes a fresh list for the BO (zero copy), points the list head at it and completes the page-flip event when the HVS reports the list latched, from the pixelvalve 0 vblank interrupt (a 2 ms poll is the safety net). The firmware's own list is never overwritten, so pointing back at it is always a valid, lock-free way out (panic, VT switch, kexec). If the first list does not latch within 100 ms the driver marks itself dead and the copy path takes over. |
| `pi.kms=2` | Adds everything below: modesets, hot-plug, CRTC B and the multi-CRTC integration. |

State is visible in `/proc/leandros_hvs` (`pikms:` lines: level, live/dead, flip, latch, late and polled counters, planes, display-list and UPM use, last error).

### Modesets (CRTC A, HDMI-A-1)

At level 2 the sink's EDID is read over the native DDC (brcmstb-i2c, E-DDC) and becomes the connector's mode list (up to 40 modes). A modeset follows Linux's disable/enable sequence (HVS channel, firmware clocks, vc6 PHY, pixelvalve, HDMI scheduler, AVI infoframe), verifies the result and reverts on failure; the boot mode is restored on kexec, HDMI audio is paused around a modeset and its N/CTS values follow the new pixel clock. COSMIC's `cosmic-randr mode` switches 720p/1080p/1440p in roughly 80-100 ms. The 1080p60 pixel clock is 148500 kHz.

Mode limits:

- A mode larger than the boot mode is allowed, but only while no dimension exceeds **7680**, the largest framebuffer the wgpu clients can be given on V3D 7.1 (`bpolicy::CLIENT_MAX_DIM`; Mesa 26.3 and newer has the V3D limit of 7680 and `gpu-env` exports `V3D_WEBGPU_OVERRIDE=1` on v3d). Larger modes are refused and not listed; **`pi.kms.big=1`** lifts the refusal.
- **`pi.kms.mode=WxH[@Hz]`** makes that EDID mode the preferred one (first in the list, `PREFERRED`), so a compositor with no saved output configuration picks it instead of the EDID's own choice. A value that is not in the list is logged and ignored.
- `pi.kms.notify=0` skips the firmware's display-done notification before the first modeset.
- `pi.kms.modetest=WxH,...` (with `.delay`, `.hold`, `.keep=1`) walks a mode sequence from a kernel thread; a trial tool, not a user knob.

4K works: 3840x2160@30 runs the greeter and COSMIC, `cosmic-randr` stays responsive, and 1000+ BOs are live without errors. Two kernel-visible rules came out of it, see [V3D](#v3d-kernel-rules).

### Planes

CRTC A has the primary plane, **two overlay planes** (zpos 1 and 2) and a **cursor plane** (up to 256x256 ARGB8888, always on top). Planes are (unless the options below are given) unity-scale linear XRGB/ARGB8888 entries after the primary in one display list, with space from the HVS's UPM allocator (which reserves the firmware's planes) and the display-list RAM; the atomic check refuses a configuration that does not fit (dlist allocator: 32 entries). A cursor move rewrites only the position word of the live list (as Linux `vc4_plane_atomic_async_update`); a change of geometry, image, or visibility builds a new list, which replaces one that has not latched yet. The overlay planes of an atomic commit go into the list of its primary flip (`KmsOverlayStage`), so both change in the same frame; only a commit without a flip writes a list of its own. The overlay `zpos` property of CRTC A is writable (the stacking order is the display-list order; the cursor stays on top, valid values 0..254); CRTC B's is immutable. Knobs: `pi.kms.cursor=0` and `pi.kms.overlays=0` remove the planes on both CRTCs.

**YUV overlays (`pi.kms.yuv=1`, off by default, not yet tried on hardware).** With the knob the overlay planes of both CRTCs also take NV12 (linear or `BROADCOM_SAND128`) and P030 (`BROADCOM_SAND128`) framebuffers, the layouts the HEVC decoder writes, so a decoded frame can go to the screen without a conversion or a GPU pass. `IN_FORMATS` lists the pairs; the column height travels in the modifier (`DRM_FORMAT_MOD_BROADCOM_SAND128_COL_HEIGHT(n)`) or, with 0 there, in the pitch. Both planes must lie in one buffer object, which may be a GPU buffer or an imported dma-buf of the video decoder. Size is 1:1 unless `pi.kms.scale=1` is given too; without it a scaled YUV plane fails the atomic check. The planes then have the `COLOR_ENCODING` (BT.601, BT.709, BT.2020) and `COLOR_RANGE` (limited, full) properties, by default BT.709 limited range as on Linux. An entry is Linux's 19 words (`yuv.rs`): the chroma plane always runs through the PPF scaler, so it needs a second UPM block, line buffers (1024 lines shared by all planes; 120 for a 1920-pixel-wide plane) and the filter kernel, which is written to display-list RAM once at start. When the firmware shows a scaled plane on HDMI1, or no display-list RAM is free, the knob has no effect (`[pikms] yuv overlays: off`).

**Scaled and mirrored overlays (`pi.kms.scale=1`, off by default, not yet tried on hardware).** With the knob an overlay's source and CRTC rectangles may differ in size, the source may start and end between two pixels, and the planes have the `rotation` property with `rotate-0`, `rotate-180`, `reflect-x` and `reflect-y` (the HVS cannot turn by 90 degrees). As in Linux each direction uses the polyphase filter for enlarging and for shrinking down to two thirds, and the trapezoidal one below that; 1/32 is the smallest size. A vertically scaled plane needs line buffers (of 1024 lines shared by all planes: an ARGB plane takes the smaller of its source and screen widths / 8 when enlarged, half of that when shrunk below two thirds); the check refuses what does not fit. The primary and the cursor stay 1:1. `SCALING_FILTER` is not offered. With `pi.kms.planetest=N` the planes test shows its overlay enlarged, upside down and small. The words are in `scaler.rs`.

### Hot-plug

At level 2 the `pikms-hpd` thread watches both ports' `HDMI_HOTPLUG` bit: a change must hold for 200 ms, a port that flaps more than 6 times in 10 s stops raising events until it has been quiet for a window. A confirmed change re-reads that port's EDID, updates the port record and sends the DRM `change` uevent for card0; as on Linux nothing is modeset on a plug and a CRTC stays enabled after an unplug until userspace disables it. The edges also arrive by interrupt (the `aon_intr` controller, SPI 239) with a 1 s sampling fallback and a storm gate (more than 20 edges in 100 ms turns the IRQ off). `pi.kms.hpd=off` disables the thread (and with it CRTC B), `pi.kms.hpdirq=0` keeps the pure 100 ms poll. A monitor should still be attached before power-on: the firmware lights the pipe the kernel adopts.

### CRTC B (HDMI-A-2)

HDMI1 is connector HDMI-A-2 on CRTC B (HVS channel 1, pixelvalve 1, interrupt SPI 110), registered through the multi-CRTC `KmsPipe` seam ([drm-kms.md](drm-kms.md#several-crtcs)), so atomic commits, `OUT_FENCE_PTR`, in-fences and vblank events work on it. It has two overlay planes and a cursor plane (`possible_crtcs` bit 1) sharing CRTC A's UPM allocator. The restriction that shapes it: the two ports share the HSM and BVB firmware clocks, which are never retuned under a live HDMI0 (that would blank it), so **CRTC B only runs a mode the sink lists whose pixel clock equals the one HDMI0 runs now**; the connector offers at most four such modes and the atomic check refuses everything else. A modeset on A is not affected by B's state. An unplug tears the pipe down, a console restore blanks HDMI1, and a fenced flip is queued from the `pikms-bfence` worker. `pi.kms.crtcb=0` turns CRTC B off; `pi.kms.hdmi1test=<seconds>` lights HDMI1 for a hardware check without DRM.

## V3D kernel rules

These are properties of the kernel GPU driver that Mesa and test programs observe.

- **Per-client address spaces.** Every DRM open gets its own V3D page table (`v3d/ctx.rs`; V3D 7.1 has one page-table base register, so the table is switched at job start with an MMU cache flush and TLB clear). The GPU virtual address namespace stays global (one allocator, `GET_BO_OFFSET` unchanged); only visibility is per client. A client's BOs are mapped into its own table, a PRIME import maps into the importer's, kernel mappings are copied into every table, and a mapping lives until the object dies. A flush timeout resets the GPU to the kernel table; running out of table memory is `ENOMEM`, never a fallback to the shared table. `v3d.ctxstat=1` logs a periodic `[v3d] ctx` line with the switch counters. Tests: `v3dmmutest` (its `TFU_MIPS` case is the mipmap job `glGenerateMipmap` submits, checked for writes outside the chain).
- **`CREATE_BO` limits.** There is no cap on the number of live BOs, only the 4 GiB address window; VA is reserved for the requested size (also for PRIME imports). Every failure is `ENOMEM` (it used to be reported as `EINTR`, which libdrm retries forever, so a compositor at 4K spun at 100 % CPU). `/proc/drm/fence_stats` has a `v3d_va:` line (spans, bytes, peak, `create_bo_nomem`). `v3dbocnt` checks it.
- **`SUBMIT_TFU` is validated.** The texture formatting unit takes raw GPU addresses and writes through them, so the kernel rejects a zero size, a missing destination BO, and an input/output address or extent outside the job's BOs with `EINVAL`. (An all-zero job once swept writes across the shared address space and hung the compositor.) Mesa's `glGenerateMipmap` path passes the check.
- **CSD jobs** have their shader and uniform addresses checked against the BOs the open listed; `v3d.csdcheck=0` turns the check off.
- **Interrupts.** A V3D core or hub interrupt line that is already asserted with an empty status register is treated as stuck (seen on the Pi's core SPI after kexec chains): it is not requested and the driver polls instead of storming. The tick also sweeps `INT_STS` in IRQ mode, so a lost done-interrupt cannot hang every job. Other `v3d.*` options: `v3d.probe`, `v3d.selftest`, `v3d.headless=WxH`, `v3d.pwr`, `v3d.sweep`, `v3d.arm` (see [Raspberry Pi 5](../hardware/raspberry-pi-5.md#v3d-gpu)).
- **Firefox/WebGL 4K.** cosmic-comp's blur capture asks GL for a texture 150 px larger than the output (4140x2460 at 4K) while v3d GL caps textures at 4096. The Mesa driconf option `v3d_nonmsaa_texture_size_limit` raises it to 7680 for the `cosmic-comp` executable only; see [Mesa and drirc](mesa.md#drirc).
- **`SUBMIT_TFU` confines the exact extents.** The destination and source ranges are computed from texel size, tiling, UIF padding and the mip chain (the smallest chain over the possible base-level hypotheses when `base_level > 0`; the V3D 7.1 integer output types that v3dv's copies use are known) and must fit their buffer objects. A rejection is logged rate-limited and counted.
- **Job order.** As in Linux's scheduler, a job whose in-fences have not signalled does not occupy the pipeline: the oldest ready job of another client runs. The jobs of one client keep their order, and so do jobs of different clients that name the same buffer. Fences may therefore retire out of order (`syncobj_core::SeqFences`). A client can hold at most as many of the queue's 64 places as are still free. A client's next job fails after 10 s of waiting for a fence from outside the queue (its fence signals, the GPU is not reset, one `[v3d] job failed` line; counted in `GET_PARAM` 22). `GET_PARAM` 23 counts jobs that overtook a waiting one, 24 the jobs taken in, 25 the render jobs done; `/bin/v3dmmutest --stats` prints them, so two calls 60 s apart give the job rate of an idle desktop.
- **`SUBMIT_CPU`** (`DRM_IOCTL_V3D_SUBMIT_CPU`, `SUPPORTS_CPU_QUEUE=1`, required by Mesa 26.3 v3dv): indirect compute dispatch, timestamp query, reset and copy of timestamp and performance queries.

## What a COSMIC frame costs

Measured on the Pi 5 at 1920x1080 with `/proc/leandros_v3d` (Firefox in a maximised window, unpatched packages): 8 to 12.5 pictures/s of a WebGL page, 61 to 62 % of the frames of a 1080p30 film dropped. The GPU was busy for only 60 to 80 % of the time. V3D is a tile renderer: a job loads and stores every tile inside its scissor box, so a job on the whole screen costs 3.6 to 4 ms however little it draws. The causes found are in upstream code, not in the kernel:

| Cause | Cost | Fix (package patch) |
|---|---|---|
| smithay creates a GL fence after every textured draw, and Mesa submits the job for each | one full-screen job per draw, about 105 jobs/s | `cosmic-comp-leandros`, `smithay-0001`: the fences are created once per frame |
| smithay's scissor box is always the whole output | small damage costs as much as a full redraw | `smithay-0002`: the scissor box is that of the damage |
| Each blur level clears a full-size texture | every blur pass is as expensive as the largest | `cosmic-comp-leandros`, `0004`: only the part that is read is cleared |
| A blur capture blits from the linear scan-out buffer, which Mesa copies with the CPU | per capture, a wait for the GPU, then 10 ms in which the compositor queues nothing (measured; that it is this copy follows from Mesa's code); about two captures per frame | `mesa-leandros`, `0005`: the TFU makes the copy |

The patches do not change how the frosted glass (blur) of windows, panel, dock and applets looks. It stays the largest cost, so **on the Pi 5 it is off by default**; COSMIC 1.12 has it on, and so does LeandrOS on every other machine. Measured on the Pi 5 at 1920x1080 with Firefox:

| Packages | Frosted glass | WebGL pictures/s | Film frames dropped |
|---|---|---|---|
| original | on | 12.1 | 61 to 68 % |
| original | off | 46 to 47 | 1 to 2 % |
| all four patches | on | 27 | 8 to 17 % |
| all four patches | off (the default) | 58 to 59 | 1 to 2 % |

To turn it on: Settings, Desktop, Appearance. The choice is saved in `~/.config/cosmic` and wins over the default, also after a restart and after `apk upgrade`.

How the default works: when the renderer is v3d, [`/bin/gpu-env`](../../ports/greetd/data/gpu-env) copies the packaged theme defaults (`/usr/share/cosmic/com.system76.CosmicTheme.*`, themes and builders) to `/run/leandros-cosmic`, writes `false` to `frosted_windows`, `frosted_panel`, `frosted_applets` and `frosted_system_interface` there, and puts that directory first in `XDG_DATA_DIRS`. The copy is complete because cosmic-config reads the defaults of a component from one directory only. It is made again after each boot, by root before greetd starts, so the login screen has the same default and a package upgrade cannot undo it. The suite `frosted` checks it.

## Limitations

- `pi.kms` defaults to 0; level 2 is the verified configuration on a real monitor, with 1080p as the usual mode.
- CRTC B cannot choose its own pixel clock (above), and modes past 7680 need `pi.kms.big=1`.
- Interlaced and double-scan modes are refused.
- The overlay planes cannot scale; clients that need scaling get it from the GPU.

## Code and tests

- Pure logic with host tests in `drivers/pikms-tests` (`cd drivers/pikms-tests && cargo test --target x86_64-unknown-linux-gnu`): timings, PHY, EDID, clocks, DDC, display lists, planes, HPD policy, CRTC B policy. `drivers/v3d-tests` and `drivers/uapi-tests` cover V3D contexts, placement and the TFU check.
- On the Pi: `drmsmoke --pikms-planes` (overlay and cursor planes of both CRTCs), `v3dmmutest`, `v3dcputest` (performance-query and indirect-dispatch CPU jobs), `v3dbocnt`; the QEMU suites SKIP the Pi-only cases.

## See also

- [drm-kms.md](drm-kms.md) — the DRM core these pipes plug into.
- [Raspberry Pi 5](../hardware/raspberry-pi-5.md) — the board, boot and V3D bring-up.
- [mesa.md](mesa.md#v3d-for-the-raspberry-pi-5) — the v3d and v3dv userspace drivers.
