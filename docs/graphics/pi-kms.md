# Raspberry Pi 5 display (pi_kms) and V3D kernel rules

On a Pi 5 the display consists of the HVS (hardware video scaler, which composes display lists), two pixelvalves and two HDMI encoders. `drivers/src/pi_kms/` drives them; the V3D 3D engine behind Mesa's `v3d` and `v3dv` has its own driver in `drivers/src/v3d/`. The display driver is off by default (`pi.kms=0`); `pi.kms=2` is the configuration that is used on a real monitor, up to 3840×2160 at 30 Hz.

The DRM interface in general is in [drm-kms.md](drm-kms.md), the Mesa side in [mesa.md](mesa.md#v3d-for-the-raspberry-pi-5), the board in [Raspberry Pi 5](../hardware/raspberry-pi-5.md).

| Part | Place | Role |
|---|---|---|
| `pi_kms` | [`drivers/src/pi_kms/`](../../drivers/src/pi_kms/mod.rs) | Display lists, vblank, HDMI modesets, hot-plug, CRTC B, overlay and cursor planes |
| Scanout glue | [`drivers/src/v3d_scanout.rs`](../../drivers/src/v3d_scanout.rs) | Registers the pipes with the DRM core; keeps the copy paths as fallback |
| V3D driver | [`drivers/src/v3d/`](../../drivers/src/v3d/mod.rs) | Job queue, a page table per client, interrupts; the UAPI is in `drm_device_interface.rs` |
| Address placement | [`drivers/src/v3d_va_core.rs`](../../drivers/src/v3d_va_core.rs) | First-fit placement of buffers in the GPU's address window |

## Kernel command-line options

| Option | Default | Effect |
|---|---|---|
| `pi.kms=0` | yes | The firmware framebuffer or the HVS flip path of `v3d_scanout` is used; the rest of the display part of this page does not apply. |
| `pi.kms=1` | | Adopt: keep the firmware's timing and clocks, take over the display list of HVS channel 0. |
| `pi.kms=2` | | Also modesets, hot-plug, planes and CRTC B. |
| `pi.kms.mode=WxH[@Hz]` | | Make this EDID mode the preferred one. A mode that is not in the list is logged and ignored. |
| `pi.kms.big=1` | off | Allow modes with a dimension above 7680. |
| `pi.kms.cursor=0`, `pi.kms.overlays=0` | 1 | Remove the cursor or overlay planes of both CRTCs. |
| `pi.kms.yuv=1` | off | YUV framebuffers on overlay planes (not yet tried on hardware). |
| `pi.kms.scale=1` | off | Scaled and mirrored overlay planes (not yet tried on hardware). |
| `pi.kms.crtcb=0` | 1 | No CRTC B. |
| `pi.kms.hpd=off` | on | No hot-plug thread, and with it no CRTC B. |
| `pi.kms.hpdirq=0` | 1 | Poll for hot-plug every 100 ms instead of using the interrupt. |
| `pi.kms.notify=0` | 1 | Skip the firmware's display-done notification before the first modeset. |
| `pi.kms.modetest=WxH,...` (`.delay`, `.hold`, `.keep=1`), `pi.kms.planetest=N`, `pi.kms.hdmi1test=<seconds>` | | Trials from a kernel thread: walk a list of modes, show test planes, light HDMI1 without DRM. |
| `v3d.ctxstat=1` | off | Log a `[v3d] ctx` line with the page-table switch counters. |
| `v3d.csdcheck=0` | 1 | Turn off the address check of compute jobs. |
| `v3d.pwr=rst` | off | Reset the whole V3D block at probe when an interrupt stays asserted after a kexec. |

The other `v3d.*` options (`v3d.probe`, `v3d.selftest`, `v3d.headless=WxH`, `v3d.sweep`, `v3d.arm`) are described in [Raspberry Pi 5](../hardware/raspberry-pi-5.md#v3d-gpu).

`/proc/leandros_hvs` shows the display state (`pikms:` lines: level, live or dead, flip and latch counters, planes, memory use, last error). `/proc/leandros_v3d` (root only) shows the V3D clock, the time spent in the bin, render, TFU and CSD stages, idle time, jobs and GPU time per process, and the last 96 jobs.

## The display driver

### Flips

A flip writes a new display list for the buffer (zero copy), points the list head at it, and completes the page-flip event when the HVS reports the list latched, from the pixelvalve's vblank interrupt (a 2 ms poll is the safety net). The firmware's own list is never overwritten, so pointing back at it is a lock-free way out for a panic, a VT switch or a kexec. If the first list does not latch within 100 ms the driver marks itself dead and the copy path takes over.

### Modesets (CRTC A, HDMI-A-1)

At level 2 the sink's EDID is read over DDC and becomes the mode list (up to 40 modes). A modeset follows Linux's sequence (HVS channel, firmware clocks, PHY, pixelvalve, HDMI scheduler, AVI infoframe), verifies the result and reverts on failure. HDMI audio is paused around it and its clock values follow the new pixel clock. The boot mode is restored at a kexec. `cosmic-randr mode` switches between 720p, 1080p and 1440p in about 0.1 s.

- A dimension above 7680 is refused and not listed (the largest framebuffer the wgpu clients get on V3D 7.1), unless `pi.kms.big=1`.
- Interlaced and double-scan modes are refused.
- An empty HDMI-A-1 is reported as disconnected while HDMI-A-2 has a monitor.

### Planes

Each CRTC has a primary plane, two overlay planes and a cursor plane (up to 256×256 ARGB8888, always on top). All planes of a CRTC are entries of one display list; the atomic check refuses what does not fit the list memory (32 entries) or the HVS's pixel memory.

- A cursor move rewrites one word of the live list. Other changes build a new list.
- The overlay planes of an atomic commit go into the list of its primary flip, so both change in the same frame.
- `zpos` of CRTC A's overlays is writable (0 to 254; the order is the order in the list). CRTC B's is immutable.
- Without the options below, a plane is linear XRGB8888 or ARGB8888 at 1:1.

With `pi.kms.yuv=1` the overlay planes also take the layouts the HEVC decoder writes: NV12 (linear or `BROADCOM_SAND128`) and P030 (`BROADCOM_SAND128`). A decoded frame can then go to the screen without a conversion. The column height is in the modifier (`DRM_FORMAT_MOD_BROADCOM_SAND128_COL_HEIGHT(n)`) or, with 0 there, in the pitch. Both planes of the format must lie in one buffer, which may be a GPU buffer or a dma-buf of the decoder. The planes get `COLOR_ENCODING` (BT.601, BT.709, BT.2020) and `COLOR_RANGE` properties, BT.709 limited range by default. A YUV plane needs line buffers (1024 lines shared by all planes) and is 1:1 unless `pi.kms.scale=1` is given too. A YUV framebuffer on a primary plane is refused.

With `pi.kms.scale=1` the source and screen rectangles of an overlay may differ in size, and the planes get the `rotation` property with `rotate-0`, `rotate-180`, `reflect-x` and `reflect-y`. The smallest size is 1/32. A vertically scaled plane needs line buffers; the check refuses what does not fit. The primary and the cursor stay 1:1, and `SCALING_FILTER` is not offered.

### Hot-plug

At level 2 the `pikms-hpd` thread watches the hot-plug bit of both ports. A change must hold for 200 ms; a port that changes more than 6 times in 10 s raises no events until it has been quiet. A confirmed change reads that port's EDID again and sends the DRM `change` uevent. As on Linux, nothing is modeset on a plug, and a CRTC stays enabled after an unplug until userspace disables it. Edges arrive by interrupt, with sampling every second as fallback; more than 20 edges in 100 ms turn the interrupt off.

A monitor should still be attached before power-on: the firmware lights the pipe that the kernel adopts.

### CRTC B (HDMI-A-2)

The second HDMI port is connector HDMI-A-2 on CRTC B, registered as an extra pipe of the DRM core ([Several CRTCs](drm-kms.md#several-crtcs)): atomic commits, `OUT_FENCE_PTR`, in-fences and vblank events work on it.

The two ports share two firmware clocks, which are not retuned under a live HDMI0, because that would blank it. So CRTC B runs only a mode that the sink lists and whose pixel clock equals the one HDMI0 runs now. The connector offers at most four such modes; the atomic check refuses all others. A modeset on A does not depend on B. An unplug takes the pipe down.

### Looking at the planes on a monitor

`pi.kms.planetest=N` starts, N seconds after the display is adopted, a picture for a person to judge and then the automatic overlay and cursor checks. The picture (`pattern.rs`) is eight colour bars, a grey ramp and a black F on the white bar, on HDMI0 and then on HDMI1 when the compositor has lit it, each step for 5 s with a `[pikms] planetest look:` line that says what should be seen. With `pi.kms.yuv=1` an NV12 copy stands to the right of the ARGB one (the two should look alike); with `pi.kms.scale=1` it is also mirrored, enlarged and reduced. The verdict line `[pikms] planetest PASS` covers only what the kernel can check itself (accepted configurations, latches, cursor moves), not what the screen showed.

## V3D kernel rules

These are the properties of the GPU driver that Mesa and test programs see.

| Topic | Rule |
|---|---|
| Address spaces | Every DRM open has its own V3D page table, switched at the start of a job. The GPU address range itself is shared (one allocator; `GET_BO_OFFSET` is unchanged), only visibility is per client. An imported buffer is mapped into the importer's table. Without memory for a table the call is `ENOMEM`; there is no fallback to a shared table. |
| `CREATE_BO` | No limit on the number of buffers, only the 4 GiB address window (and the [page charge per user](drm-kms.md#limits-per-user)). Every failure is `ENOMEM`. A new buffer is zeroed and cleaned out of the CPU cache. `/proc/drm/fence_stats` has a `v3d_va:` line. |
| `SUBMIT_TFU` | The texture formatting unit writes through raw GPU addresses, so the kernel computes the exact source and destination ranges (texel size, tiling, padding, mipmap chain) and refuses with `EINVAL` a job that leaves the buffers it lists, has size zero or has no destination. An imported dumb buffer (a decoder's frame) is a valid source. |
| `SUBMIT_CSD` | The shader and uniform addresses must lie in the buffers the job lists. |
| `SUBMIT_CPU` | Supported (`SUPPORTS_CPU_QUEUE=1`; Mesa 26.3 v3dv needs it): indirect compute dispatch, timestamp queries, reset and copy of timestamp and performance queries. |
| Job order | As in Linux's scheduler, a job whose in-fences have not signalled does not block the pipeline: the oldest ready job of another client runs. The jobs of one client keep their order, and so do jobs of different clients that name the same buffer. Fences can therefore retire out of order. |
| Queue size | 512 unfinished jobs, half of them for one client; 65536 buffers named by all queued jobs, half for one client. A submit beyond that waits, 2 s longer than the jobs in front of it can; a submit without memory for its lists is `ENOMEM`. |
| Fence timeout | A job that has waited 10 s since its submit for a fence from outside the queue fails, together with the jobs its client has queued by then; later submits run. The GPU is not reset. One `[v3d] job failed` line is logged. |
| Hang | A job that hangs the GPU fails alone, and the GPU is reset. |
| Interrupts | A line that is asserted with an empty status register is treated as stuck: the driver polls. The tick also checks the status in interrupt mode, so a lost interrupt cannot hang the queue. |

`GET_PARAM` extensions: 22 counts jobs failed by the fence timeout, 23 jobs that overtook a waiting one, 24 jobs taken in, 25 render jobs done. `v3dmmutest --stats` prints them.

cosmic-comp's blur asks GL for a texture 150 pixels larger than the output, which at 4K exceeds v3d's 4096 limit. A driconf option raises the limit for `cosmic-comp` only; see [Mesa](mesa.md#drirc).

## What a COSMIC frame costs

V3D is a tile renderer: a job loads and stores every tile inside its scissor box, so a job on the whole screen costs 3.6 to 4 ms at 1920×1080 however little it draws. Four causes of needless full-screen work were found in upstream code, and package patches remove them:

| Cause | Patch |
|---|---|
| smithay creates a GL fence after every textured draw, and Mesa submits a job for each (about 105 jobs/s) | `cosmic-comp-leandros`, `smithay-0001`: one fence per frame |
| smithay's scissor box is always the whole output | `smithay-0002`: the scissor box is that of the damage |
| Each blur level clears a full-size texture | `cosmic-comp-leandros`, `0004`: only the part that is read is cleared |
| A blur capture copies from the linear scanout buffer with the CPU | `mesa-leandros`, `0005`: the TFU makes the copy |

The frosted glass (blur) of windows, panel, dock and applets stays the largest cost, so on the Pi 5 it is off by default. Measured at 1920×1080 with Firefox in a maximised window:

| Packages | Frosted glass | WebGL pictures/s | Frames of a 1080p30 film dropped |
|---|---|---|---|
| original | on | 12.1 | 61 to 68 % |
| original | off | 46 to 47 | 1 to 2 % |
| patched | on | 27 | 8 to 17 % |
| patched | off (the default) | 58 to 59 | 1 to 2 % |

To turn it on: Settings, Desktop, Appearance. The choice is saved in `~/.config/cosmic` and wins over the default.

The default works like this: when the renderer is v3d, [`/bin/gpu-env`](../../ports/greetd/data/gpu-env) copies the packaged theme defaults (`/usr/share/cosmic/com.system76.CosmicTheme.*`) to `/run/leandros-cosmic`, writes `false` to `frosted_windows`, `frosted_panel`, `frosted_applets` and `frosted_system_interface` there, and puts that directory first in `XDG_DATA_DIRS`. The copy is whole because cosmic-config reads the defaults of a component from one directory. It is made at each boot before greetd starts, so the login screen has the same default and a package upgrade cannot undo it. The suite `frosted` checks it.

## Limits

- CRTC B cannot choose its own pixel clock.
- YUV and scaled overlays are untried on hardware and off by default.
- The HVS cannot rotate by 90 degrees.

## Tests

| Test | Covers |
|---|---|
| `drivers/pikms-tests` (host; `cargo test --target x86_64-unknown-linux-gnu` there) | Timings, PHY, EDID, clocks, DDC, display lists, planes, hot-plug policy, CRTC B policy |
| `drivers/v3d-tests`, `drivers/uapi-tests` (host) | V3D page tables, placement, the TFU check |
| `drmsmoke --pikms-planes` (on the Pi) | Overlay and cursor planes of both CRTCs |
| `v3dmmutest` (on the Pi) | Separation of clients; `TFU_MIPS` is the job `glGenerateMipmap` submits |
| `v3dcputest` (on the Pi) | CPU jobs: performance queries, indirect dispatch |
| `v3dbocnt` (on the Pi) | Many buffers, `ENOMEM` at the end of the window |
| `scripts/pi-display-report.sh` (on the Pi) | Collects the display and GPU log lines, `/proc/leandros_hvs` and the Mesa options file (`--rate`: GPU job rate; `--soak`: long watch); `scripts/pi-display-report-test.sh` tests it anywhere |

The QEMU suites skip the cases that need a Pi.
