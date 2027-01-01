# The COSMIC desktop

LeandrOS boots, on both architectures, to a graphical login that hands off to a full
[COSMIC](https://github.com/pop-os/cosmic-epoch) desktop: compositor, panel and dock with
applets, launcher, Settings, terminal, file manager, store, D-Bus activation, a desktop
portal, PipeWire audio, and Shut Down / Restart that power the machine off. COSMIC comes
from Alpine edge packages, a few of them rebuilt in
[forain/leandros-apk](https://github.com/forain/leandros-apk); everything beneath it
(kernel, servers, shims, launchers and system services) is LeandrOS. It runs in QEMU
(virtio-gpu), on Intel and NVIDIA PCs and on the Raspberry Pi 5.

| Page | What it covers |
|---|---|
| [login.md](login.md) | greetd and cosmic-greeter, `greeter-launch`, PAM, autologin, the greeter's log |
| [session.md](session.md) | the session launcher, `cosmic-session`, busd, the system services (`leandros-sysbus`), the panel, the portal, power-off |
| [flatpak.md](flatpak.md) | cosmic-store: Flatpak through libflatpak, packages through the PackageKit facade over `apk` |
| [limitations.md](limitations.md) | what the desktop cannot do yet, and why |

## The process tree

```
init
 ├─ serial getty (ttyS0) and text logins on VT 2..6
 └─ /bin/greeter-real ── greetd                                       [VT 1]
     ├─ greeter session (root):
     │    cosmic-comp (kiosk) → greeter-launch → cosmic-greeter        [uid 990]
     │                                               ↓ authenticates over greetd IPC
     └─ user session (the account that logged in):
          sh -c '. /etc/profile; exec start-cosmic'  →  dbus-run-session
            ├─ busd                the session D-Bus broker
            │    └─ started on demand: leandros-sysbus (login1, UPower, PolicyKit1,
            │       NetworkManager, BlueZ, PackageKit, …), xdg-desktop-portal
            │       + xdg-desktop-portal-cosmic + xdg-permission-store
            ├─ pipewire (+ WirePlumber, the LeandrOS sink, pipewire-pulse)
            └─ cosmic-session      supervisor
                 ├─ cosmic-comp           Wayland compositor
                 ├─ cosmic-settings-daemon, cosmic-notifications
                 ├─ cosmic-panel          Panel + Dock and their applets
                 ├─ cosmic-bg, cosmic-osd, cosmic-launcher (+ pop-launcher),
                 │  cosmic-app-library, cosmic-workspaces, cosmic-files-applet, cosmic-idle
                 └─ on demand: cosmic-term, cosmic-settings, cosmic-files, Firefox, …
```

- **init** supervises the graphical login next to the serial getty and the VT logins
  ([../userland/programs.md](../userland/programs.md#init)). The output of greetd's whole
  chain goes to `/var/log/greetd.log`.
- **greetd** runs the greeter session and, after a login, the user's session
  ([login.md](login.md)).
- **cosmic-session** starts cosmic-comp first, waits until the compositor reports
  `WAYLAND_DISPLAY`, then starts the rest ([session.md](session.md)).

Every process of the user's session, the compositor included, runs as the user. The
greeter's compositor runs as root unless the kernel command line has `seat=1 greeter=user`
([login.md](login.md#limitations--open-work)).

## Where COSMIC comes from

The COSMIC programs are packages named in `ports/alpine/<arch>.lock`
([../userland/ports.md](../userland/ports.md#how-ports-are-built)). The meta package
`cosmic-leandros` in `ports/alpine/world` pins the whole set at one version (COSMIC 1.12):
vanilla Alpine packages, plus `-leandros` rebuilds of cosmic-comp, cosmic-idle and the
programs that Alpine builds without GPU rendering, always at the version of their Alpine
counterpart. `scripts/alpine-lock.py match` stops the build when the lock mixes versions.
`scripts/mkfs-f2fs-populated.py` installs them where the packages put them (`/usr/bin`)
and adds `/bin` symlinks for the LeandrOS launch scripts.

`LEANDROS_COSMIC_FROM_SOURCE=1` cross-builds COSMIC from the `../cosmic-epoch` checkout
instead (recipes in `ports/cosmic-*`); it is kept for one release cycle.

COSMIC is dynamically linked against the image's `ld-musl`, because `dlopen` is on its
critical path (EGL in cosmic-comp, Mesa's driver loader, cosmic-panel)
([../userland/libc.md](../userland/libc.md#dynamic-musl)).

## Rendering

COSMIC renders on the GPU and never falls back to software silently.
[`/bin/gpu-env`](../../ports/greetd/data/gpu-env) chooses the renderer once per boot; every
launcher sources it (`/etc/profile`, `/bin/greeter-real`, `start-cosmic-leandros`). It asks
`/bin/gpuprobe` what card0 is, creates a GBM + EGL context the way cosmic-comp does and
reads `GL_RENDERER` back. Order of preference:

| `LEANDROS_RENDERER_PATH` | What it is | When |
|---|---|---|
| `zink` | OpenGL on Vulkan over the Venus capset | virtio-gpu with `venus=on` |
| `zink` | OpenGL on Mesa's NVK | an NVIDIA card (driver name `nouveau`); `nvrm.desktop=0` turns it off |
| `iris` | Mesa's Intel driver | Intel graphics (i915) |
| `v3d` | Mesa's v3d, clients on Vulkan (v3dv) | Raspberry Pi 5 |
| `virgl` | OpenGL passthrough over the virgl capset | a host with GL but no Vulkan, UTM on macOS |
| `refused` | no hardware renderer | the launcher exits 78; init prints the reason once and stops respawning |

- `LEANDROS_RENDERER=zink|iris|virgl` forces one path, still verified.
- Software rendering (softpipe) needs an explicit opt-in: `LEANDROS_RENDERER=software`, a
  file `/etc/leandros/renderer` that contains `software`, or the marker
  `/etc/leandros/allow-software-render`. A banner in the log says so.
- The clients render on the GPU too: the libcosmic programs have the `wgpu` feature, and
  `gpu-env` exports `ICED_BACKEND=wgpu` and `WGPU_BACKEND=vulkan` or `gl`. Where wgpu cannot
  get a context (a host GL below GLES 3.1 or with fewer than four storage-buffer blocks per
  stage) the clients use `wgpu,tiny-skia` and a banner explains it.
  `LEANDROS_ICED_BACKEND` or `/etc/leandros/iced-backend` overrides the choice.
- On the Raspberry Pi 5 the frosted glass (blur) of the theme is off by default, because
  it costs more than half of the frame rate ([../graphics/pi-kms.md](../graphics/pi-kms.md)).

The graphics stack itself is in [../graphics/README.md](../graphics/README.md).

## Design decisions

### Few COSMIC source patches

Temporary debug edits to COSMIC are fine; permanent fixes belong on the LeandrOS side
(kernel, shims, launchers, staging). A COSMIC symptom is evidence about LeandrOS until
proved otherwise. Patches are accepted only for upstream bugs, and they live in the
`forain/leandros-apk` recipes; the other `-leandros` rebuilds only change build features.

| Patch | What it fixes |
|---|---|
| [cosmic-comp 0001](../../ports/cosmic-comp/0001-toplevel-info-weak-window.patch) | each closed window left one GL texture alive, because a toplevel handle held a strong reference to its window (a port of Smithay#1562 / cosmic-comp#2084; remove when upstream merges it) |
| [cosmic-comp 0002](../../ports/cosmic-comp/0002-kms-frame-callbacks-while-dpms-off.patch) | clients stalled while an output was powered off, because nothing drove frame callbacks; a throttled timer sends them |
| [cosmic-comp 0003](../../ports/cosmic-comp/0003-idle-inhibit-ignores-powered-off-outputs.patch) | an idle inhibitor on a powered-off output no longer switches the outputs back on |
| [cosmic-comp 0005](../../ports/cosmic-comp/0005-corner-radius-reduce-instead-of-error.patch) | a corner radius or blur padding too large for its surface is reduced to fit; before, the compositor ended the client, and the panel and the dock stayed away |
| [cosmic-idle 0001](../../ports/cosmic-idle/0001-screen-off-inhibit-no-wake.patch) | cosmic-idle no longer powers the outputs on when Firefox takes its screensaver inhibitor after screen-off |

The packages also carry the patches that lower the cost of a frame on the Pi 5
([../graphics/pi-kms.md](../graphics/pi-kms.md#what-a-cosmic-frame-costs)).

Two patches were avoided by other means. `cosmic-session` would start `cosmic-greeter` as a
screen locker that locks at once without logind; the greeter binary is therefore staged as
`cosmic-greeter-login`, so that spawn fails once and harmlessly
([ports/cosmic-greeter/README.md](../../ports/cosmic-greeter/README.md)). A
cosmic-session timeout patch went when the kernel's `shutdown(2)` and poll wake-ups were
fixed ([ports/cosmic-session/README.md](../../ports/cosmic-session/README.md)).

Software that is not COSMIC is patched where that is the right fix: busd
([session.md](session.md#busd)), greetd ([login.md](login.md#the-greetd-deltas)), brush,
sudo-rs, the portal frontend and Mesa.

### GPU rendering only

Software rendering is never a target and never a reason to patch COSMIC: a softpipe
desktop composites one frame every few seconds and hides a broken GPU path. Performance is
measured on the GPU path only.

### Match Linux exactly

Most kernel work for the desktop was not a new feature but exact Linux behaviour: a
multithreaded GPU desktop finds compatibility gaps that no test suite had found (signal
reset and de-threading in `execve`, per-process tables keyed by thread id, dropped socket
flags, futex keys and deadlines, `mincore`). Each fix has a regression test in `userland/`
([../development/testing.md](../development/testing.md)).

### A blank screen is one of four states

A component that shows nothing is **absent from the image**, **staged but never started**,
**started but crashing**, or **running but drawing nothing**. They look the same and need
different work, so an investigation starts by finding out which one it is.

## Code & tests

| Where | What |
|---|---|
| [ports/greetd/](../../ports/greetd/) | greetd recipe, patches, PAM stack, `greetd.conf`, `/etc/profile`, `gpu-env`, the greeter launchers |
| [userland/greeter-launch/](../../userland/greeter-launch/) | the greeter's privilege drop |
| [artifacts/m6-session-data/start-cosmic-leandros](../../artifacts/m6-session-data/start-cosmic-leandros) | the session launcher |
| [ports/busd/](../../ports/busd/), [ports/dbus/](../../ports/dbus/) | the broker and its patches, `session.conf`, the `.service` files, the system bus's configuration |
| [ports/sysbus/](../../ports/sysbus/) | `leandros-sysbus`: the system services, the seat process, `busctl`, the PackageKit helper |
| [ports/portal/](../../ports/portal/), [ports/udev/](../../ports/udev/) | portal configuration; udev rules, udisks2 and gvfs configuration |
| [ports/cosmic-comp/](../../ports/cosmic-comp/), [ports/cosmic-idle/](../../ports/cosmic-idle/), [ports/cosmic-session/](../../ports/cosmic-session/), [ports/cosmic-greeter/](../../ports/cosmic-greeter/), [ports/cosmic-wgpu/](../../ports/cosmic-wgpu/), [ports/pop-launcher/](../../ports/pop-launcher/) | COSMIC patches, notes and source builds |
| [scripts/mkfs-f2fs-populated.py](../../scripts/mkfs-f2fs-populated.py) | what lands in the image |

The session tests are listed on the pages of the parts they check.

## See also

- [../graphics/README.md](../graphics/README.md): the GPU paths the desktop renders on
- [../input.md](../input.md): evdev, libinput, the libseat and libudev shims
- [../servers/tty-and-vt.md](../servers/tty-and-vt.md): virtual terminals, DRM master per VT, the seat process
- [../audio.md](../audio.md): PipeWire in the session
- [../getting-started/logging-in.md](../getting-started/logging-in.md): accounts and how to log in
- [../userland/ports.md](../userland/ports.md): packages and ports
