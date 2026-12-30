# What the desktop still cannot do

The COSMIC desktop logs in, renders on the GPU and shuts down cleanly on both
architectures, but it is not yet everything a Linux COSMIC installation is. This page
lists the gaps and why each exists. The
[project board](https://github.com/users/forain/projects/1) tracks the work.

## Session services

- **No document portal.** The portal package is built without `xdg-document-portal` and
  the file-transfer service. FileChooser, Screenshot, ScreenCast, Settings and Access
  work; programs get plain `file://` addresses.
- **No sleep states.** Suspend, hibernate and hybrid sleep answer `NotSupported`. Power
  management is shut down and restart.
- **No screen locker.** Lock in the power applet does nothing.
- **Shutdown inhibitors are not enforced.** logind "block" inhibitors are accepted only.
- **Services run as the session user**
  ([session.md](session.md#services-as-the-session-user-refusing-honestly)), so
  `SetLocale` and `SetTimezone` are `AccessDenied` for a normal user. The backlight is the
  one sysfs file opened to group `video`.
- **No `locale -a`**, so "Add language" in Settings lists nothing. timedate1 has no NTP
  switch, SwitcherooControl no PRIME, and there is no at-spi registry.
- **Battery and Bluetooth applets need hardware.** The battery applet shows data only
  where the kernel has a battery (a laptop; QEMU has none). The Bluetooth applet needs an
  adapter (`/dev/hci0`).
- **Brightness and volume keys** are mapped for the HP EliteBook 840 G5 only; the keys of
  another machine appear as `kbd: unmapped sc` lines until they are mapped.
- **cosmic-monitor shows no CPU frequency.** There is no `cpufreq` in `/sys`
  (`/proc/cpufreq` is LeandrOS's own file).
- **cosmic-initial-setup's Network pages** work only with `DBUS_SYSTEM_BUS_ADDRESS` set as
  in the session, not from a bare shell.
- **A headless screenshot needs a stored grant** in the permission store; without one the
  call waits for a dialog ([session.md](session.md#the-desktop-portal)).
- **gnome-keyring is not unlocked by the login.**

## Login and privilege

- **The greeter's compositor runs as root** unless the kernel command line has
  `seat=1 greeter=user` ([login.md](login.md#limitations--open-work)). In the user's
  session every COSMIC process runs as the user.
- **The greeter's own session is not recorded in utmpx.**
- **The libseat and libudev shims are not seatd and udevd.** Without `seat=1` the
  compositor opens its devices itself. The libudev shim knows input, DRM and backlight
  devices only; the real `libudev.so.1` is in `/usr/lib/eudev` for udisks2 and gvfs
  ([../input.md](../input.md)).
- **File capabilities are not honoured by `execve`**, and some resource limits are stored
  without effect ([../servers/security.md](../servers/security.md)).

## Applications and toolkits

- **`cosmic-term` and `cosmic-settings` can crash while they exit.** A thread of iced's
  event loop uses a Wayland display that winit has already freed. The fault is in the
  application (Linux with musl crashes the same way; glibc usually hides it), costs
  nothing visible, and is deliberately not patched.
- **Panel applets render on the CPU** ([session.md](session.md#the-panel-and-its-applets)).
- **On a host GL below GLES 3.1** the clients fall back to the CPU renderer with a banner;
  the compositor still renders on the GPU.
- **No Xwayland.** The package is in the image as a dependency of cosmic-session, but it
  is switched off (`COSMIC_DISABLE_XWAYLAND=1`, `--no-xwayland`).
- **A virgl client that runs out of file descriptors while it submits loses its GPU
  context**, as on Linux. The limits are 1024 (soft) and 524288 (hard).
- **cosmic-player** plays with sound through the patched PipeWire plugin of
  [`ports/gstreamer`](../../ports/gstreamer); sound on x86_64 is not verified. The check is
  `gstsession.py <arch> <outdir>`.
- **Firefox decodes video in hardware only where a driver exists**: H.264 and HEVC through
  VA-API on the laptop, HEVC through V4L2 on the Pi 5
  ([../graphics/v4l2-hevc.md](../graphics/v4l2-hevc.md)). Elsewhere (QEMU, other codecs,
  10-bit HEVC) it decodes in software.

## Display and hardware

- COSMIC runs in QEMU, on Intel graphics, on an NVIDIA RTX 3070 and on the Raspberry Pi 5
  ([../hardware/README.md](../hardware/README.md)). On the Pi 5 the frosted glass is off
  by default and frame rates are lower than on a PC
  ([../graphics/pi-kms.md](../graphics/pi-kms.md)).
- **cosmic-comp is never fully idle**: it allocates and frees on every wake-up. That is
  upstream behaviour.
- Log-out from the power applet back to the greeter is not verified on hardware.

## Ruled out

These were suspected and are not limitations; do not reopen them without new evidence.

- "libcosmic cannot render": the programs waited for a D-Bus answer that busd never sent
  ([session.md](session.md#busd)).
- "More than four applets kill the panel": one listening socket could not be duplicated or
  passed to another process; fixed in the net server.
- "The first start of an application is slow": first and second start take the same time
  on a fresh image.

## See also

- [README.md](README.md), [login.md](login.md), [session.md](session.md), [flatpak.md](flatpak.md)
- [../servers/security.md](../servers/security.md): the privilege gaps
- [../graphics/README.md](../graphics/README.md): GPU paths and what they need from the host
