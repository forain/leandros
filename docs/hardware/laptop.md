# HP EliteBook 840 G5 (laptop)

The second real x86_64 machine is an all-Intel laptop: Core i5-8350U with UHD 620 graphics
(`8086:5917`), an eDP panel, NVMe, Intel 8265 Wi-Fi and Bluetooth, Intel Ethernet (e1000e), a Synaptics
I2C touchpad with a pointing stick, a USB webcam and an HD Audio codec with a microphone. LeandrOS runs
the COSMIC desktop on it from a USB stick or from the internal NVMe next to Linux. What does not work:
suspend to RAM does not resume, DisplayPort outputs are unverified, Thunderbolt and the fingerprint
reader have no driver.

## Status

| Device | Driver | State |
|---|---|---|
| Graphics, eDP panel | `drivers/src/i915/` with Mesa iris and ANV | Works; linear, X-tiled and Y-tiled scanout |
| External HDMI | same, `i915.extout=1 i915.extpipe=1` | Works (4K@30 beside the panel), opt-in |
| External DisplayPort, USB-C display | same | Written, not verified on the machine |
| Wi-Fi 8265 | `iwlwifi` | Works: WPA2, WPA3, 802.11n and 802.11ac at 80 MHz |
| Bluetooth | [servers/bluetooth.md](../servers/bluetooth.md) | Works |
| Ethernet | `e1000e` | Works |
| NVMe | `drivers/src/nvme.rs` | Works; read-only unless `nvme.rw=1` or it holds the booted root |
| Battery, AC, lid, power button | `drivers/src/acpi_power/` | Work |
| Panel backlight, brightness keys | `i915/backlight.rs`, PS/2 keys | Work |
| Keyboard backlight | Firmware (Fn key) | Not controlled by the system |
| Touchpad | `i2c_hid.rs`, `hid_ptp.rs` | Works (multitouch); polled |
| Keyboard and its lock LEDs, pointing stick | PS/2 | Work |
| Webcam | `drivers/usb/src/uvc.rs`, `/dev/video0` | Works, 30 frames per second |
| Sound, microphone | `hda.rs`, `hda_capture.rs` ([audio.md](../audio.md)) | Work; no HDMI or DisplayPort audio |
| Temperature sensors | `coretemp`, `intel-pch-thermal`, ACPI thermal zones ([drivers.md](drivers.md#temperature-sensors-and-emergency-power-off)) | Work |
| Suspend to RAM | [pc.md](pc.md#suspend) | Does not resume |
| Thunderbolt, fingerprint reader | none | Not supported |

Most of these drivers build as loadable modules ([kernel/modules.md](../kernel/modules.md)). Remote
deployment and logs are in [development/remote.md](../development/remote.md).

At boot `lapinv` prints a read-only inventory of the machine's ACPI devices and PCI functions
(`lapinv=0` disables it; `lapinv.smbus=0` and `lapinv.acpi=1` change what it includes).

## Booting: the stick and the NVMe dual boot

- **The Limine USB stick** ([pc.md](pc.md#booting-from-a-usb-stick)). The machine's own disk is not
  touched.
- **The internal NVMe next to Linux.** The firmware starts `systemd-boot`, whose default entry is
  Linux; LeandrOS is the entry `leandros.conf`. The installer (`leandros-install`,
  [userland/installer.md](../userland/installer.md)) shrinks the Linux file system and adds a private
  FAT boot partition (Limine, kernels, initrds) and the root and home volumes. The shared ESP gets only
  `/EFI/leandros/` and `/loader/entries/leandros.conf`; `espctl repair-esp` puts those back. The
  `scripts/dualboot-*-test.sh` suites check that Linux's file systems and every original ESP file stay
  unchanged.

### Updating the laptop kernel

```sh
scripts/device-update.sh laptop <expected-tag> --via-linux USER@HOST \
    [--trial-only] [--append ARGS] [--persist ARGS] [--sync-root]
```

The script deploys the kernel built in this tree as a trial, boots it once, checks it and promotes it,
all under one device lock. It needs `LEANDROS_REMOTE` set to the laptop and a build newer than HEAD.
The checks: SSH works, the booted slot is `trial` with the deployed id, `uname -v` contains the tag,
the kernel log has no panic, watchdog or oops line, and the trial stays up through a watch window
(180 s; `DEVUPDATE_NETWATCH_WAIT` overrides). A failed check exits 1 and keeps the previous good kernel;
a power cycle boots it. The script never changes the default boot entry and never prints a command
line.

| Option | Meaning |
|---|---|
| `--via-linux USER@HOST` | **Always pass it on the dual-boot laptop.** The kernel cannot set a firmware boot variable, and the firmware's default is Linux, so the trial reboot goes through Linux: the script waits for Linux's SSH and runs `bootctl set-oneshot leandros.conf` and a reboot there. `LEANDROS_DUALBOOT_LINUX` sets the same |
| `--trial-only` | Everything except the promote |
| `--append ARGS` | Kernel arguments for the trial entry only. Every option on this page is a kernel argument, so this is how to try one |
| `--persist ARGS` | Like `--append`, and the promote keeps them on the good entry. Otherwise `remote.py espctl cmdline good ...` changes the defaults |
| `--sync-root` | After the checks, update the root file system from the same build, then promote |

## Display

The driver is `drivers/src/i915/`. It answers the i915 UAPI for Mesa (GEM, execbuffer, a GPU address
space per context) and provides KMS; the DRM side is in
[graphics/drm-kms.md](../graphics/drm-kms.md). On a stick written by `write-usb.sh` for the Intel image
it is started by `i915.uapi=1 i915.exec=1 i915.kms=1`.

QEMU has no Intel GPU. The display code is tested against a register simulator (`i915/sim.rs`,
`i915.fake=1|2`, host tests in `drivers/i915-tests`) and proven on the laptop with **pipe CRCs**:
`i915.kmscrc=1` logs the checksum of every pipe's output once a second, so the same picture shown two
ways can be compared exactly.

### The internal panel

The panel's EDID is read over the AUX channel and served through sysfs and the `EDID` property. Its
preferred timing (1920x1080 here) is the mode; the firmware's mode is the fallback.

### Scanout formats: tiling and compression

`ADDFB2` with modifiers and the `IN_FORMATS` property offer, on the primary plane of every pipe:

| Modifier | State | Notes |
|---|---|---|
| `LINEAR` | on | |
| `X_TILED` | on | |
| `Y_TILED` | on | What `cosmic-comp` picks |
| `Y_TILED_CCS` (render compression) | **opt-in**, `i915.ccs=1` | Off because boots with it hung now and then right after KMS came up. Pipes A and B only, width up to 3840 |

The hardware cursor image and `i915.kmsdump` are linear only. `i915.ccstrace=1` logs every CCS step.

Other KMS features: cursors of 64, 128 and 256 pixels, asynchronous page flips, vblank waits and
events, `CRTC_GET_SEQUENCE` and `CRTC_QUEUE_SEQUENCE`, and `IN_FENCE_FD` (a non-blocking commit returns
at once and the next one is `EBUSY` while the fence is pending).

### Display workarounds

The Gen9 display workarounds that Linux applies are programmed at start. `i915.dispwa=0` skips them.

### External outputs and multi-monitor

The HDMI port and the two DisplayPort outputs that reach the USB-C jacks and the dock are opt-in:

| Option | Effect |
|---|---|
| `i915.extout=1` | Probe the external connectors (hotplug, EDID) and report them. Alone they cannot be lit and are shown as disconnected (`i915.extout_show=1` lists them) |
| `i915.extout=1 i915.extpipe=1` | Also light them on a second and third pipe; DRM then has up to three CRTCs |
| `i915.hpd_settle_ms=N` | Ignore a hotplug drop within `N` ms after a modeset (default 200, at most 10000), because a monitor drops the signal for a moment when it locks again |
| `i915.hdmi_dvi=0\|1\|2` | HDMI infoframes: always, never (default), or as the EDID says |
| `i915.dp_normal_late=1` | For a DisplayPort monitor that stays black after link training |

**HDMI works** on the laptop: a 3840x2160@30 desktop beside the panel, driven by `cosmic-comp`, through
the hand-over from greeter to session. **DisplayPort and USB-C display output are written** (link
training with fallback to lower rates, retraining on a short hotplug pulse, the `link-status` property)
**but not verified on the machine.** COSMIC's extended and mirrored layouts and lid handling have not
been tried by a person.

`scripts/laptop-display-trial.py` helps with trials on the machine: `snapshot` and `compare` show what a step (a replug, a pointer on the second screen) changed in `/proc/i915`, `boots` boots an armed `i915.ccs=1` trial several times, and `crc` judges the pipe CRCs of `i915test ytc`.

How it behaves:

- **Hotplug.** A plug or unplug probes the port again and sends the `change` uevent so the compositor
  rescans. A pipe whose monitor was unplugged runs on until the compositor disables it.
- **Limits.** The HDMI mode list is cut at the lowest of the port's limit, an adaptor's limit and the
  monitor's EDID.
- **Commits.** An atomic commit over several CRTCs is all or nothing.
- **Safety.** If the panel's pipe underruns while extra pipes are lit, the extra pipes are turned off.
  Kexec and suspend disable them first.
- `/proc/i915` has an `extflip:` line per pipe with flips, stuck flips and underruns.

In QEMU, `i915.pipeb_stub=4` runs the same code on the simulator with a simulated HDMI and DisplayPort
monitor; `i915.sim_plug=<mask>` plugs them at boot. The suite `i915hotplug` (`drmsmoke --hotplug-sim`)
covers plug, enable, retrain, unplug while lit and replug.

### Speed

Firefox runs WebRender and WebGL on the GPU (60 frames per second at 720p) and decodes H.264 through
VA-API. `scripts/laptop-ffcheck.sh` checks this; its exit status says pass or fail. Canvas 2D drawing is
done by the CPU and is slow, as it is under Linux with the same Firefox build.

## ACPI power, battery, backlight and hotkeys

`drivers/src/acpi_power/` contains an AML interpreter (`aml.rs`, host tests in
`drivers/acpi-aml-tests`), a driver for the embedded controller (`ec.rs`) and `power.rs`, which
evaluates the battery and AC methods and polls for events in the `kacpid` thread every 200 ms. A small
interpreter is enough because this machine's battery methods are plain AML over controller fields. It
provides:

- **`/sys/class/power_supply/{BAT0,AC}`**. UPower reads these, and the COSMIC battery applet shows
  them. A battery that reads all zero (a failed controller read) counts as absent.
- **`/sys/class/backlight/intel_backlight`**. `brightness` is writable by root and by group `video`,
  so the session's brightness slider and keys work. The brightness keys arrive from the PS/2 keyboard
  (`E0 12`, `E0 17`), as do mute and volume.
- **Lid and power button** as the evdev device "ACPI Power Buttons" (`SW_LID`, `KEY_POWER`).
- **No keyboard backlight in `/sys/class/leds`.** The firmware switches it on the Fn key, so UPower exports
  none and the applet hides the slider.
- **Power-off on an empty battery.** The warning is critical from 10 %. At 5 % init shuts the system
  down. If init has not done so within 60 s, the kernel asks it once more and powers off itself 20 s
  later; 30 s after that the power is cut without waiting for a sync that hangs. The last writes of a
  very slow disk can be lost then, as in a power failure; that is intended, because the battery would
  do the same a little later. A critical temperature uses the same path
  ([drivers.md](drivers.md#temperature-sensors-and-emergency-power-off)). Suite `batlow`.
  [`scripts/battery-trial.sh`](../../scripts/battery-trial.sh) tests this on a real laptop: it shows the values
  to compare with Linux, records the run down to the power-off and judges it after the next start.

| Option | Meaning |
|---|---|
| `acpi_power=0` | Off |
| `acpi_power.fake=1` | Fake battery, AC and keyboard backlight, for QEMU |
| `acpi_power.gpe=1` | Also run other general-purpose event methods |
| `acpi_power.trace=1`, `acpi_power.ecdump=1` | Log every controller access; dump the controller at start |

The first battery sample after boot can read "AC absent, 0 A"; it is right from about 40 s on.

## USB-C and Thunderbolt

The USB-C ports hang on the Thunderbolt controller's xHCI, which powers down when nothing is plugged
in. The USB stack detaches its devices and leaves it alone when its registers read all ones
(`usb.tbxhci=0` disables that guard; see [pc.md](pc.md#xhci-host-controller)). Thunderbolt itself has
no driver.

## Touchpad: I2C-HID Precision Touchpad

The pad (Synaptics `SYNA3071`, I2C address `0x2c`) can work as a PS/2 mouse or as an I2C-HID Precision
Touchpad. The system uses I2C when the pad is there, which gives multitouch:

- `drivers/src/dw_i2c.rs` is the polled DesignWare I2C controller driver, and `i2c_acpi.rs` finds the
  devices behind it from ACPI ([kernel/i2c.md](../kernel/i2c.md)).
- `hid_desc.rs` parses HID report descriptors and `hid_ptp.rs` decodes touchpad reports into evdev
  multitouch events (protocol B; palms are dropped). Host tests: `drivers/hid-desc-tests`.
- `i2c_hid.rs` polls every 8 ms while fingers are down and every 100 ms when idle. The pad's interrupt
  line is not used.
- If the I2C pad fails (setup error, 20 transfer errors in a row for more than 2 s, or 64 reports of
  an unknown kind), the node is removed and the PS/2 driver takes over
  (`touchpad: i2c failed (...), back to ps2`). While I2C is active the PS/2 side still passes the
  pointing stick.
- Without a `touchpad=` option the driver first looks in ACPI without touching the pad, because merely
  listening on I2C switches the pad out of PS/2 mode.

The pad is the evdev node "CPD0 06CB:82F1 Touchpad" (`BUS_I2C`, five slots), which libinput treats as a
touchpad; see [input.md](../input.md).

| Option | Meaning |
|---|---|
| `touchpad=i2c\|ps2` | Force one mode |
| `touchpad.debug=1`, `touchpad.fail=1`, `touchpad.verify=0` | Trace; force the fallback; skip the `GET_REPORT` check at setup |
| `i2c=0`, `i2c.debug=1` | No I2C controllers; trace |
| `i2c_hid=probe`, `i2c_hid.listen=1` | Read descriptors only; the old listen mode |

## Webcam

The camera is a USB video class device. `drivers/usb/src/uvc.rs` parses its descriptors (MJPEG, YUY2,
NV12), negotiates the stream and reassembles frames from isochronous transfers. `kernel/src/v4l2/camera.rs`
exposes it as `/dev/video0` (group `video`) with the usual V4L2 capture calls, memory-mapped buffers and
exposure controls. It delivers 30 frames per second at 640x480.

| Option | Meaning |
|---|---|
| `uvc.ae_prio=0\|1\|dev` | Auto-exposure priority; the default 0 keeps the frame rate constant (before it was set, this camera ran at 10 frames per second) |
| `uvc.ae_mode=<value>`, `uvc.exposure=auto\|manual:<100us>` | Exposure mode and time |
| `uvc.selftest=<N>` | Capture `N` frames at start and log their sizes |
| `uvc.fake=1` | A fake camera for QEMU |

`camtest` (`camtest 30`, `yuyv`, `--mmap`, `--fps`, `--ae-prio N`, `--exposure N`) captures frames and
writes `/tmp/cam.jpg`.

## Wi-Fi: the Intel 8265

The radio, its rate control, aggregation and all `iwlwifi.*` options are described in
[drivers.md](drivers.md#wi-fi). What is specific to this machine:

- 5 GHz at 80 MHz with two streams works and is preferred. On 2.4 GHz the default is 20 MHz;
  `iwlwifi.ht40_24=1` allows 40 MHz, which measured two to three times slower on a crowded band.
- WPA3-Personal works against a real access point, also in transition mode. Once WPA3 has worked for a
  network, WPA2 is refused for it; `netctl forget-sae SSID` clears that. `iwlwifi.sae=0` forces WPA2.
- The access point can renew the group key and the pairwise key on a running link.
- `scripts/wifibench.py` measures the real link from a wired machine.

## Smaller things

- The PS/2 keyboard, mouse and pointing stick have Linux's names and ids, so libinput recognises them.
- The TSC rate comes from CPUID leaves `0x15` and `0x16`.
- This unit has no ambient light sensor and no accelerometer.
- The fingerprint reader (`138a:00ab`) has no kernel driver on any system; the userspace driver
  `libfprint-validity` would reach it through usbfs. Not tried.

## Open items

- DisplayPort and USB-C display output, COSMIC's multi-monitor layouts, lid handling.
- Render compression (CCS) as the default: the occasional hang is not explained.
- Suspend to RAM ([pc.md](pc.md#suspend)).
- Brightness keys and touchpad gestures need a person at the machine; automated checks only prove the
  plumbing.

## See also

- [pc.md](pc.md): the USB stick, the USB stack, reboot and suspend
- [drivers.md](drivers.md): iwlwifi, sensors and the driver rules
- [graphics/drm-kms.md](../graphics/drm-kms.md): the DRM core the i915 driver plugs into
- [development/remote.md](../development/remote.md): remote deployment and the device lock
