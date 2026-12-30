# HP EliteBook 840 G5 (laptop)

The second real x86_64 machine is an all-Intel HP EliteBook 840 G5 (Core i5-8350U, Gen9.5 GT2 "UHD 620" `8086:5917`, eDP panel, NVMe, Intel 8265 Wi-Fi
and Bluetooth, e1000e Ethernet, I2C touchpad). The machine description, ACPI power, warm reboot, suspend, USB-C, touchpad, webcam, microphone and the
trial-kernel update script are in the laptop section of [pc.md](pc.md#hp-elitebook-840-g5-laptop). This page holds what grew around it in
November and December 2026: the display stack (scanout formats, external outputs and multi-monitor), the Wi-Fi radio, and how the machine is booted and
updated next to another operating system.

## Booting: the stick and the NVMe dual boot

The laptop boots LeandrOS in two ways:

- **The Limine USB stick** (the original arrangement, [pc.md](pc.md#booting-from-a-usb-stick)): the machine's own disk is not touched.
- **The internal NVMe next to a Linux install.** The firmware boots `systemd-boot`, whose default entry is Linux; LeandrOS is the entry `leandros.conf`. The installer
  (`leandros-install`) shrinks the Linux filesystem under a set of safety gates (guard bit, durable undo, crash-injection tests), and
  `espctl` uses a *shared* layout: a private FAT boot partition (Limine, `limine.conf`, kernels and initrds, an owner marker), the root and home volumes
  of LeandrOS, and only these additions to the shared ESP: `/EFI/leandros/{BOOT*.EFI,limine.conf,.leandros-owned}` and `/loader/entries/leandros.conf`. A `repair-esp` verb puts
  those back; Linux's filesystems and every original ESP file are checked unchanged by the dual-boot suites (`dualboot-*-test.sh`).

**Trial kernels on the dual-boot laptop go through Linux.** The kernel has no EFI runtime `SetVariable`, so LeandrOS cannot ask the firmware for a one-shot boot of itself, and
the default entry is Linux. `remote.py reboot` and `deploy-kernel --reboot` therefore take `--via-linux USER@HOST` (or `LEANDROS_DUALBOOT_LINUX`): once the trial is armed and
LeandrOS reboots, the script waits for Linux's sshd, runs `sudo -n bootctl set-oneshot leandros.conf && sudo -n systemctl reboot`, then waits for LeandrOS as usual. Always pass it on
this machine. The whole cycle (deploy, check the booted slot and id, `uname -v`, kernel log, a netwatch window, promote) is one command,

```sh
scripts/device-update.sh laptop <expected-tag> --via-linux USER@HOST [--trial-only] [--append ARGS] [--persist ARGS]
```

(details in [pc.md](pc.md#updating-the-laptop-kernel) and [development/remote.md](../development/remote.md#scriptsdevice-updatesh-deploy-verify-promote-in-one-command)).
`--trial-only` does everything except promote; `--append ARGS` adds kernel command-line arguments to the trial entry only; `--persist ARGS` is `--append` whose arguments
the promote keeps on the good entry. Without `--persist`, trial knobs never become defaults: `remote.py espctl cmdline good ...` changes the defaults explicitly. Every knob in
this page is a kernel command-line token, so `--append` is how to try one.

## Display

The graphics driver is `drivers/src/i915/` ([graphics/drm-kms.md](../graphics/drm-kms.md#the-i915-backend)); Mesa iris and ANV sit on its i915 UAPI. There is no QEMU model of i915, so most of
the scanout and output work below was written against a register simulator (`drivers/src/i915/sim.rs`, `SimHw`) and host tests in `drivers/i915-tests`, then proven on the laptop with
**pipe CRCs**: `i915.kmscrc=1` logs the CRC of every pipe's scanout once a second (and on change), so the same image scanned out two ways can be compared exactly, and a deliberately mis-laid
framebuffer shows up as a different CRC.

### The internal panel

The eDP panel's EDID is read over AUX channel A and served through sysfs and the `EDID` blob property; its preferred detailed timing becomes the primary mode when it matches the native
size (the GOP mode stays the fallback). On this machine that is a 128-byte EDID and 1920x1080. EDIDs of every connector are trimmed to whole 128-byte blocks, as Linux does.

### Scanout formats: tiling and compression

`ADDFB2` with modifiers and `IN_FORMATS` offer, on the primary plane of the eDP pipe and of the external pipes:

| Modifier | State | Notes |
|---|---|---|
| `LINEAR` | always | |
| `X_TILED` | on | `PLANE_CTL` tiling bits 12:10 = 1, `PLANE_STRIDE` in 512-byte units (pitch a multiple of 512), 4 KiB-aligned `PLANE_SURF`; a legacy `ADDFB` of a BO with X GEM tiling works too |
| `Y_TILED` | on | tiling bits = 4, stride in 128-byte units (pitch a multiple of 128), whole 32-row tile rows; watermarks follow Linux's `skl_compute_plane_wm` for Y (the primary-plane watermarks programmed at a modeset are the per-level maximum of the linear and Y results, so any modifier a later flip uses is covered) |
| `Y_TILED_CCS` | **opt-in**, `i915.ccs=1` | render-compressed scanout (`PLANE_CTL` bit 15, `AUX_DIST`/`AUX_OFFSET`, WA #1125, the CCS plane as plane 1 of `ADDFB2`; pipes A and B only, width up to 3840, no async flip). It is off by default because a boot with CCS on hung intermittently right after KMS registration (2 of 3 trials); with it off the machine boots every time |

`cosmic-comp` picks `X_TILED` for every scanout framebuffer on eDP and a 4K HDMI output. Pipe CRCs of the same image linear, X-tiled and Y-tiled are equal on pipe A and on the external pipe; a
CCS A/B (`ccs=0` against `ccs=1`) was inconclusive because the greeter's focus sat on different outputs in the two runs, so the default stays off. Still linear-only: the hardware cursor image copy
(it refuses a tiled framebuffer) and `i915.kmsdump`; Yf is `EINVAL`. `i915.ccstrace=1` logs and flushes one line per CCS step plus a 250 ms heartbeat for diagnosing a hang.

### Display workarounds

The Gen9 display workarounds Linux applies are programmed at start-up: `CHICKEN_PAR1_1` bits 15 and 3 (WA #0390, the compression hash), `DCPR_1` `MASK_WAKEMEM`, and `DISP_ARB_CTL`
bits 31 and 15. Read-backs are logged. `i915.dispwa=0` skips them (for an A/B).

### External outputs and multi-monitor

The DDI ports beside eDP (HDMI, and the two DP++ ports DDI-B and DDI-C that reach the USB-C jacks and the dock) are **opt-in**:

| Knob | Effect |
|---|---|
| `i915.extout=1` | probe the external connectors (VBT child devices, hotplug state from the PCH, DP DPCD over AUX, EDID over GMBUS or I2C-over-AUX) and report them to the DRM layer; alone, they have no CRTC and are hidden from clients as disconnected (`i915.extout_show=1` lists them for debugging) |
| `i915.extout=1 i915.extpipe=1` | additionally **light** them: real second and third pipes, transcoders, DPLLs and DDI sequencers (`extpipe.rs`, `pipeb.rs`); the DRM core then has up to three CRTCs |
| `i915.hpd_settle_ms=N` | a hotplug drop that follows a modeset within N ms (default 4000, at most 10000) is absorbed, because the sink drops HPD for a moment when it relocks |

State on the real laptop: **HDMI works** (a 3840x2160@30 desktop on an external monitor with the eDP panel, `cosmic-comp` driving both after login, the desktop surviving the greeter-to-session
hand-over, Firefox running, underruns stable). The earlier "no signal" was the monitor on the wrong input. **DP SST and USB-C DP-in are written** (DPCD capabilities, link-rate and lane choice
as Linux's `compute_link_config`, clock recovery and equalisation training with vswing and pre-emphasis adjust, TPS3 at HBR2, fall-back to a lower rate or fewer lanes with the DPLL
reprogrammed, retrain on a short HPD pulse and the `link-status` property) but **have not been verified on the real laptop**; COSMIC's extended and mirrored layouts, lid and
hot-plug behaviour on hardware, and the DDB split across two real pipes are the open items. DDI-D is unsupported.

`scripts/laptop-display-trial.py` helps with trials on the machine: `snapshot` and `compare` show what a step (a replug, a pointer on the second screen) changed in `/proc/i915`, `boots` boots an armed `i915.ccs=1` trial several times, and `crc` judges the pipe CRCs of `i915test ytc`.

Behaviour worth knowing:

- **Hot-plug.** The `i915-hpd` thread feeds every DDI B/C pulse to the extra-pipe sequencers (a long pulse re-probes and re-plans, a short one checks the DP link) and sends a `change card0 drm`
  uevent so `cosmic-comp` rescans. An unplug while lit keeps the pipe running on its last state until the compositor disables it; a framebuffer that is destroyed first points the pipe at a black
  surface so nothing scans freed memory.
- **Display buffer and watermarks.** The display data buffer is split between one to three pipes with ordered moves (a pipe's blocks are never written over another's while both are live),
  SAGV is turned off with at least one extra pipe, and cursor watermarks cover wide cursors (a cursor planted on eDP once overwrote the HDMI pipe's DDB range and made the external image roll; the live
  DDB is now updated together with the watermarks). A pipe-A underrun with extra pipes lit trips a breaker that turns the extra pipes off; kexec and suspend disable them first.
- **Commits.** A multi-CRTC atomic commit is all-or-nothing: out fences, every extra pipe's check and every extra-pipe event are taken before any is applied. `OUT_FENCE_PTR` follows Linux (the fd is
  installed after a successful commit, `EFAULT` before, `TEST_ONLY` creates none). A `NONBLOCK` commit with `IN_FENCE_FD` returns at once and a worker waits the fence (also with a modeset and on
  pipe B); a fence that never signals keeps the commit pending as in Linux. `DRM_IOCTL_CRTC_QUEUE_SEQUENCE` and the matching event are implemented on the generic vblank core.
- **QEMU.** `i915.pipeb_stub=4` runs the real extra-pipe code on the simulated register file behind a simulated HDMI sink on DDI-B and a DP 1.2 sink on DDI-C; `i915.sim_plug=<mask>` plugs at
  boot and a root ioctl plugs, unplugs or sends a short pulse. The `i915hotplug` suite (`drmsmoke --hotplug-sim`) exercises plug, enable, retrain, unplug while lit, and replug on the other pipe.
  `i915.pipeb_test=hdmi1|hdmi2|dp1|dp2` (with `pipeb_mode=WxH`, `hdmi_dvi=0`, `dp_rate`, `dp_lanes`, `dp_tps3=0`) are the bring-up exercisers used in monitor sessions.
- **External flips.** A flip on pipe B or C waits for its in-fences and for the rendering into its buffer, is written by the `i915-pipeb-stub` worker and completes on that pipe's own frame counter
  and `PLANE_SURFLIVE` (woken by the pipe's flip-done or vblank interrupt). `/proc/i915 extflip:` counts flips, flips that never showed (`stuck`) and underruns per pipe.
- **DP link loss.** A link that cannot be trained again sets the connector's `link-status` to `Bad` and sends the uevent; a modeset on it (or writing `Good`) trains it anew.
  `i915.dp_normal_late=1` holds the idle pattern until the transcoder runs, for a sink that stays black after training.
- **HDMI limits.** The mode list is cut at the lowest of the port's limit (VBT), a DP++ adaptor's (read at DDC address 0x40) and the sink's EDID; a DVI sink gets 165 MHz.
  `i915.hdmi_dvi`: 1 (default) sends no infoframes, 0 always does, 2 follows the EDID.

## Wi-Fi: the Intel 8265

The radio, its rate control and its Block Ack handling are described in [drivers.md](drivers.md#wi-fi). Recent facts from the real laptop:

- **2.4 GHz HT40 is opt-in** (`iwlwifi.ht40_24=1`, default off). The 20/40 coexistence decision is made from the scan (the AP must offer a secondary channel and no 40 MHz-intolerant BSS may be in the
  span) and logged (`coex 20/40 (2.4 GHz): allowed/refused, ...`). It associates and runs at MCS 15/40 when enabled, but on a congested band 40 MHz measured two to three times slower than 20 MHz
  (about 25 against 74 Mbit/s down), so the default is 20 MHz. 5 GHz VHT80 at 2x2 works with HT40/VHT TX on by default.
- **TX A-MSDU is opt-in** (`iwlwifi.amsdu=1`, default off): it measured slower on 5 GHz VHT80 (155 against 173 Mbit/s up). Aggregates use a single CCMP packet number; EAPOL and management frames are never
  aggregated; `/proc/net/wifi` has a `tx_amsdu` counter.
- **WPA3-Personal works against a real access point in transition mode.** SAE with hunt-and-peck or hash-to-element (HKDF, tested against hostapd's known answers), constant-work PWE derivation,
  PMF with BIP and SA Query, message-3 RSNE/RSNXE compared against the beacon, and the Transition Disable indication are implemented in the shared connection manager (`wifi_sae`, `iwl_sae`).
  The firmware's `MGMT_MCAST_KEY` (IGTK) command must be the 68-byte Linux v1 layout with a key id; the 64-byte form made the 8265 firmware assert. WPA2-PSK is used as the fallback **only
  when the AP never answers SAE**; once SAE has worked for a profile and BSS, or a Transition Disable KDE was seen, WPA2-PSK is refused for that network and the fact is stored in the profile's slot file
  (it survives a reboot; `netctl forget-sae SSID|UUID` clears it, or set the profile's `akm` to `psk`). `iwlwifi.sae=0` forces WPA2.
- **Key renewal.** A group key that the firmware refuses does not end the link and is not acknowledged, so the access point sends it again and it is installed then. With a TKIP group key the old one stays valid during the change. The access point can renew the group key and, with a new 4-way handshake, the pairwise key while the link runs. The driver takes the old pairwise
  key out of the receiver, delivers what arrived under it and only then starts the packet numbers of the new one; if the renewal fails, the link ends and is made again.
- `iwlwifi.ht40=0`, `iwlwifi.txmimo=0`, `iwlwifi.vht=0` and the rest of the knob table are in [drivers.md](drivers.md#wi-fi-qos-ht-and-block-ack).

## Smaller things proven on this machine

- **Keyboard and stick.** The PS/2 keyboard, mouse and pointing stick have Linux names and ids (`AT Translated Set 2 keyboard`, `PS/2 Generic Mouse`, `DualPoint Stick` with `INPUT_PROP_POINTING_STICK`);
  `psmouse` runs Linux's `trackpoint_detect` (the stick answers `0xFC` to `0xE1`, so it is not a TrackPoint-protocol device) and the nodes appear in the dynamic `/sys/class/input` that libinput reads.
  The keyboard backlight is changed by the firmware itself on its Fn key and is not forwarded; there is no OS-side backlight driver because the DSDT has no named method for it.
- **Video and WebGL.** Firefox runs WebRender on iris, WebGL on the GPU and decodes H.264 through the iHD VA-API driver (the RDD process uses no CPU ticks, against hundreds without VA-API).
  `scripts/laptop-ffcheck.sh` is the check; its last line and exit status say pass or fail.
- **Time.** The TSC rate comes from CPUID `0x15`/`0x16` and the PIT measurement agrees to about 0.01 %.
- **Storage.** The f2fs `lxchain` fsync format (`f2fs.lxchain`, default on, `=0` off) costs about 5 % more per fsync on the internal NVMe and is 2.5 times faster on a Linux-formatted volume on the USB stick.
- **Installer.** The GUI installer window opens maximised on the laptop (the request is re-sent once the toplevel exists).

## Open items

- DP and USB-C DP-in on the real laptop, COSMIC extended and mirrored layouts, lid handling and hot-plug with a person at the machine.
- CCS as the default: needs a one-output A/B so both settings scan out the same content, and an explanation of the intermittent hang.
- S3 suspend (see [pc.md](pc.md#suspend)); Thunderbolt is inventoried only.
- Whether a quiet 2.4 GHz band gains from HT40.

## See also

- [pc.md](pc.md) — the machine, power, suspend, touchpad, webcam and the trial-kernel update
- [drivers.md](drivers.md) — iwlwifi and the driver rules
- [graphics/drm-kms.md](../graphics/drm-kms.md#the-i915-backend) — the DRM core the i915 backend plugs into
- [development/remote.md](../development/remote.md) — the remote deploy tooling and the device lock
