# i915 display driver

`drivers/src/i915/` drives the Intel Gen9.5 GPU of the laptop (see [PC hardware](../hardware/pc.md#hp-elitebook-840-g5-laptop)). It answers the i915 UAPI for Mesa's iris and ANV, and provides KMS through the [`gpu_uapi` and `gpu_kms` seams](drm-kms.md#gpu_uapi-and-gpu_kms). With `i915.kms=1` the panel works, with linear, X-tiled and Y-tiled scanout. The external outputs (HDMI and DisplayPort on DDI-B and DDI-C) are opt-in and were proven with one HDMI monitor.

`I915` in the kernel configuration is `y`, `m` or `n`; the module reaches the core through the `kapi_kms_*` exports.

## Kernel command-line options

| Option | Default | Effect |
|---|---|---|
| `i915.kms=1` | off | KMS on the device; without it the rest of this page does not apply |
| `i915.fake=1\|2` | off | Fake registers, so that the driver runs under QEMU (which models no Intel GPU) |
| `i915.extout=1` | off | Report the external connectors and handle hot-plug |
| `i915.extout_aux=0` | 1 | Skip the AUX probe at boot |
| `i915.extout_show=1` | off | Also show connectors that have no CRTC |
| `i915.extpipe=1` | off | Drive pipes B and C on the external ports; needs `extout` |
| `i915.hpd=0` | 1 | No hot-plug interrupt; the live bit is polled every 2 s |
| `i915.hpd_debounce_ms` | 100 | Debounce of a hot-plug |
| `i915.hpd_settle_ms` | 200 (at most 10000) | A drop this soon after a modeset is ignored |
| `i915.hdmi_dvi` | 1 | 1: DVI timing without infoframes; 0: HDMI; 2: as the sink's EDID says |
| `i915.dp_normal_late=1`, `i915.dp_rate`, `i915.dp_lanes`, `i915.dp_tps3=0` | | DisplayPort link training variants |
| `i915.ccs=1` | off | Offer the CCS modifier |
| `i915.ccstrace=1` | off | One log line per CCS step and a heartbeat every 250 ms |
| `i915.hwcursor=0` | 1 | No cursor plane |
| `i915.kms_clflush` | 2 | 2: a flip flushes the CPU cache only for buffers that can hold unflushed writes; 3: always for PRIME buffers |
| `i915.ddb=0` | 1 | Keep the firmware's display-buffer allocation |
| `i915.ddb_test=1` | off | Shrink plane 1A for ten seconds and count underruns |
| `i915.dispwa=0` | 1 | Skip the display workarounds |
| `i915.kms_psr=1`, `i915.kms_fbc=1` | off | Keep panel self refresh or framebuffer compression if the firmware enabled them |
| `i915.vblank_irq=0` | 1 | Poll for vblank |
| `i915.vblank=0` | 1 | Synchronous flips with 60 Hz timer events |
| `i915.kmscrc=1`, `i915.kmscrc_src` | off | Log the pipe CRC after flips (hardware only) |
| `i915.pipeb_stub=1..4` | off | Test pipes: 1 timer flips, 2 register simulator, 3 pipes B and C, 4 the real HDMI and DP sequencers on simulated sinks |
| `i915.pipeb_test=pll\|dryrun`, `i915.pipeb_port`, `i915.pipeb_dpll` | | Lock a DPLL once, or log the HDMI register plan without writing |

`/proc/i915` shows the state, including `cursor_size` and a FIFO underrun counter.

## The panel (pipe A)

- **Mode.** The panel's EDID is read over AUX A and served in sysfs and as the `EDID` property. Its preferred timing becomes the mode when it matches the native size; the firmware's mode is the fallback. No modeset is done on pipe A.
- **Flips** are queued, armed after the render fence and completed at the vblank that latches them. `WAIT_VBLANK` and the sequence ioctls use the display interrupt.
- **Async flips.** `DRM_MODE_PAGE_FLIP_ASYNC` changes the surface at once. With `ALLOW_MODESET`, or with a change of pitch or size, it is `EINVAL`. `DRM_CAP_ASYNC_PAGE_FLIP` is 1.
- **Cursor.** Square ARGB images of 64, 128 or 256 pixels; any other is `EINVAL` in the atomic check. `DRM_CAP_CURSOR_WIDTH/HEIGHT` report 256.
- **Scanout memory.** `I915_GEM_MMAP_OFFSET` gives one offset per buffer and caching mode; write-combining and uncached requests map write-combining.
- **Watermarks and display buffer.** Watermarks follow Linux's `skl_compute_wm` from the PCODE latencies. With only pipe A lit, plane 1A gets blocks 0 to 860 and the cursor 860 to 892; with more pipes the buffer is split in proportion ([`ddb.rs`](../../drivers/src/i915/ddb.rs)). The programmed watermarks are the maximum over the linear, X-tiled (with the Gen9 memory-bandwidth workaround) and Y-tiled results, so they hold for whatever modifier a later flip uses.
- **Workarounds.** At start the driver applies Linux's Gen9.5 display workarounds ([`dispwa.rs`](../../drivers/src/i915/dispwa.rs)) and turns off PSR and FBC.

## Formats and tiling

| Modifier | State | Constraints |
|---|---|---|
| `LINEAR` | Offered | |
| `I915_FORMAT_MOD_X_TILED` | Offered | Pitch a multiple of 512. A legacy `ADDFB` of a buffer with GEM tiling X works too. |
| `I915_FORMAT_MOD_Y_TILED` | Offered | Pitch a multiple of 128, whole 32-row tile rows, surface aligned to 4 KiB. cosmic-comp picks it for every scanout framebuffer. |
| `I915_FORMAT_MOD_Y_TILED_CCS` | Only with `i915.ccs=1` | Plane 1 of the framebuffer is the aux surface. Off by default because the laptop hung now and then right after KMS registration when it was offered. |
| Yf | `EINVAL` | |

The register arithmetic (`hw::plane_stride_reg`, `plane_ctl_tiling_bits`, `y_tiled_pixel_offset`, `tile_rows`) is tested on the host in `drivers/i915-tests`. A tiled framebuffer cannot be the source of a cursor image, and `i915.kmsdump` skips it.

Two images that differ only in layout give the same pipe CRC. `i915test` scans a known image out each way (`xt`, `xtb`, `yt`, `ytb`) and compares; that is how tiling is proven on the hardware.

## External outputs

With `i915.extout=1`:

- **Ports.** The external DDI ports come from the VBT child devices (DDC pin, AUX channel, type), or from `SFUSE_STRAP`. The laptop has DDI-B and DDI-C, both DP++, so each is a DP connector and an HDMI-A connector, as on Linux. The connectors have ids `0x100+i`, the encoders `0x180+i`, and connector 1 is reported as eDP.
- **EDID.** DisplayPort reads it over native AUX (I2C over AUX), HDMI over GMBUS. The detailed timings become modes. HDMI modes are limited by the port, by a DP++ adaptor and by the sink's EDID, as Linux does; a native HDMI port has no adaptor limit.
- **Hot-plug.** The PCH hot-plug interrupt is acknowledged in the handler and passed to the `i915-hpd` thread, which debounces, probes again and sends a DRM `change` uevent when the connection or the modes changed (see [sysfs view](drm-kms.md#sysfs-view-of-the-connectors)). A short pulse is only logged.

With `i915.extpipe=1` as well, the driver lights the ports ([`pipeb.rs`](../../drivers/src/i915/pipeb.rs), [`extpipe.rs`](../../drivers/src/i915/extpipe.rs)):

- HDMI and DisplayPort SST bring-up, with the shared display buffer, DPLL ([`wrpll.rs`](../../drivers/src/i915/wrpll.rs)), CDCLK, power wells ([`power.rs`](../../drivers/src/i915/power.rs); a well the BIOS requested is never released) and voltage-swing tables ([`buf_trans.rs`](../../drivers/src/i915/buf_trans.rs)).
- A flip on pipe B or C waits for its in-fences and for the pipe's own vblank; the event completes when the frame counter and `PLANE_SURFLIVE` show the new surface.
- A pipe that the greeter lit is taken over by the session, and set again only if its configuration changed.
- A framebuffer that is destroyed is replaced by a black surface on every pipe that shows it.
- A DisplayPort link that cannot be trained again sets `link-status` to Bad and sends a uevent; the next modeset trains it anew.

The external outputs stay opt-in because cosmic-comp with the extra connectors has had little testing on the laptop.

## Tests

| Test | Covers |
|---|---|
| [`userland/i915test`](../../userland/i915test/src/main.rs) | The UAPI and KMS on the device (`kms_*` cases, tiling CRC cases) |
| Suites `i915crtc2`, `i915multi`, `i915hotplug` and the other `i915*` suites | `i915test` and `drmsmoke --crtc2`, `--crtc3`, `--multi`, `--hotplug-sim` against the fake device and the test pipes under QEMU |
| `drmsmoke --hotplug [--fake]` | Waits up to 60 s for a hot-plug record; `--fake` makes one |
| `drivers/i915-tests` (host) | Register arithmetic, watermarks, display buffer |

## Limits

- Real behaviour can only be proven on the laptop.
- CCS on the hardware is unproven.
- Variable refresh is not programmed.
