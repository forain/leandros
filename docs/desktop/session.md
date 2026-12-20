# The COSMIC session

After a login, `start-cosmic-leandros` brings up a session bus, PipeWire and
`cosmic-session`, which in turn supervises the compositor, the panel and the rest of
COSMIC. This page covers that chain: the launcher, the supervisor's choreography, the
D-Bus broker and the system services LeandrOS provides in place of systemd's, the panel
applets, the launcher backend, the desktop portal, and Shut Down / Restart.

## Overview

| Piece | Where it comes from | Role |
|---|---|---|
| `start-cosmic-leandros` | [artifacts/m6-session-data/start-cosmic-leandros](../../artifacts/m6-session-data/start-cosmic-leandros) | replaces upstream's bash/systemd `start-cosmic`; sets the environment, starts PipeWire, then `dbus-run-session -- cosmic-session cosmic-comp --no-xwayland` |
| `dbus-run-session` + `busd` | [ports/dbus/session-pkg](../../ports/dbus/session-pkg/), [ports/busd](../../ports/busd/) | the session bus, with `.service` activation |
| `cosmic-session` | upstream `epoch-1.3.0`, unmodified ([ports/cosmic-session](../../ports/cosmic-session/README.md)) | launch-pad supervisor of the session |
| `leandros-sysbus` | [ports/sysbus](../../ports/sysbus/) | login1, locale1, UPower, power-profiles, PolicyKit1, RealtimeKit1 |
| xdg-desktop-portal | [ports/portal](../../ports/portal/) | `org.freedesktop.portal.Desktop` with the COSMIC backend |
| PipeWire | [ports/pipewire](../../ports/pipewire/) | audio graph, the virtio-snd sink, pipewire-pulse, ScreenCast streams |
| `pop-launcher` | [ports/pop-launcher](../../ports/pop-launcher/README.md) | the search backend behind `cosmic-launcher` |

## How it works

### The launcher

[`start-cosmic-leandros`](../../artifacts/m6-session-data/start-cosmic-leandros) is a POSIX
`sh` script that is brush-safe: no bashisms, no `sleep`, no FIFOs, no login-shell
recursion. Upstream's `start-cosmic` is bash and assumes systemd, `systemctl`, a
login-shell re-exec and gnome-keyring, none of which exist here. In order, it:

1. sets `XDG_RUNTIME_DIR` (`/run/user/<uid>`), `HOME` and the four `XDG_*_HOME`
   directories — cosmic-config `create_dir_all`s under `$XDG_CONFIG_HOME/cosmic` and fails
   with `NoConfigDirectory` without them, and cosmic-bg's per-output state needs
   `XDG_STATE_HOME`;
2. on first login, does what `xdg-user-dirs-update` does: creates `Desktop`, `Documents`,
   `Downloads`, … and writes `user-dirs.dirs` (an existing file is the user's and is left
   alone) — cosmic-files-applet and the file choosers look these up;
3. sets `PATH` to cover `/bin` (cosmic-session spawns children by bare name through Rust
   std's `PATH` lookup, and the session binaries live in `/bin`) and addresses everything
   brush itself executes by absolute path, because brush's own exec search does not fall
   through `/usr/bin` → `/bin`;
4. aliases the system bus to the session bus (below);
5. forces the KMS backend (`COSMIC_BACKEND=kms`, `COSMIC_RENDER_DEVICE=226:0`, `DISPLAY`
   and `WAYLAND_DISPLAY` unset so cosmic-comp's auto-detect cannot pick a nested backend),
   sources `/bin/gpu-env`, and refuses to start (exit 78) if there is no GPU renderer;
6. sets `COSMIC_DISABLE_OVERLAY_SCANOUT=1` — *not* `COSMIC_DISABLE_DIRECT_SCANOUT`, which in
   smithay clears a flag union that includes the cursor plane — and leaves
   `SMITHAY_USE_LEGACY` unset, because the atomic path is the only one that can program a
   cursor plane;
7. starts PipeWire once per runtime directory (it starts WirePlumber, the
   `leandros-snd-sink` virtio-snd sink and `pipewire-pulse` itself), unless
   `LEANDROS_NO_PIPEWIRE=1`;
8. execs `dbus-run-session -- /bin/cosmic-session /bin/cosmic-comp --no-xwayland` (or
   `cosmic-session` directly if a bus address is already set).

Under greetd the same environment arrives through `/etc/profile`, and the `gpu-env` step is
a no-op the second time (`LEANDROS_RENDERER_DECIDED`). From a root shell the session can
still be started by hand with `sh /bin/start-cosmic-leandros`; with the greeter running, a
second compositor started that way never gets DRM master on VT 1 and cannot present.

### cosmic-session's choreography

`cosmic-session` is a launch-pad `ProcessManager`, not systemd, and with `/run/systemd/system`
absent its systemd calls reduce to logged warnings
([m6-session-choreography](../../artifacts/notes/m6-session-choreography.md)).

- **One readiness gate.** cosmic-comp is started first with `COSMIC_SESSION_SOCK`, one end
  of a `socketpair`. cosmic-session then blocks on `env_rx.await` until the compositor
  sends `SetEnv{WAYLAND_DISPLAY}` over it. Nothing else in the session sleeps or polls.
- **Four children are fatal at spawn**: cosmic-comp, cosmic-settings-daemon,
  cosmic-notifications and cosmic-panel. A missing binary panics the whole session;
  everything else (cosmic-bg, -osd, -launcher, -app-library, -workspaces, -files-applet,
  -idle) is tolerated.
- **notifications and panel are a mutually restarting pair** sharing a socketpair
  (`DAEMON_NOTIFICATIONS_FD`/`PANEL_NOTIFICATIONS_FD`).
- **Children inherit nothing they were not given.** launch-pad pipes each child's stderr and
  registers no handler for it, so a child's diagnostics reach the log only through
  cosmic-session's relay — when cosmic-session dies, the session log goes quiet even though
  the desktop keeps running.
- **Session stderr is kept in `/tmp`.** `start-cosmic-leandros` redirects its own stderr (inherited by cosmic-comp, the panel, applets and notifications) to `/tmp/cosmic-session-<uid>.log`, and the greeter launcher sends greetd's, the greeter's and its compositor's to `/tmp/greeter.log`. One previous generation is kept as `.1`, rotated at start. They are plain redirects because there is no `tee` or FIFO to pipe through; before this the output went to pipes nobody read.
- **Login sessions join the session cgroup.** sshd, greetd and the greeter-launch sessions create `/sys/fs/cgroup/user.slice/user-<uid>.slice/session-<id>.scope` (greetd through its session worker, keyed by the session pid), owned by the user, as `/bin/login` does for console logins, so per-session accounting and logind's view of the processes match. The step is best effort: on failure the session stays in the parent's cgroup.

The kernel surfaces this choreography depends on are all ours and all guarded by
`userland/scmtest`: `F_SETFD` on socket fds (launch-pad clears `FD_CLOEXEC` on inherited
`SOCK_CLOEXEC` sockets before `execve`), each `memfd_create` being a distinct inode even with
the same name (smithay-client-toolkit names every `wl_shm` pool
`"smithay-client-toolkit"` and seals it), enough pipes for ~14 components each holding three
stdio pipes, and `shutdown(SHUT_WR)` being a half-close.

### busd

[busd](https://github.com/dbus2/busd) (crates.io 0.5.0) is the session broker: a pure-Rust
D-Bus broker from the zbus authors, built static-musl. The reference `dbus-daemon` was also
ported ([ports/dbus/RUNTIME-NOTES.md](../../ports/dbus/RUNTIME-NOTES.md)) and kept as a
reference; busd is what runs. `dbus-run-session` is a POSIX-sh script that starts busd on the
fixed address `$XDG_RUNTIME_DIR/bus`, waits for it by busy-polling a regular file, and exports
`DBUS_SESSION_BUS_ADDRESS` to the session.

busd is not COSMIC, so it is patched freely; `build.sh` applies the patches in name order:

| Patch | What it does |
|---|---|
| `current-thread-runtime.patch` | a single-threaded tokio runtime; kept from an investigation, neither necessary nor sufficient for anything now |
| `missing-destination-is-bus.patch` | a non-signal with no destination is addressed to the bus (D-Bus spec), not dropped: xdg-dbus-proxy answers a filtered call by sending `Peer.Ping` with no destination, so before this a Flatpak app's call to a name outside its policy (gjs: `StartServiceByName org.gtk.vfs.Daemon`) never got its error and timed out after 25 s |
| `service-unknown-reply.patch` | replies `org.freedesktop.DBus.Error.ServiceUnknown` to a method call addressed to a well-known name nobody owns, instead of dropping it |
| `start-service-activation.patch` | real `.service`-file activation: `StartServiceByName`, `ListActivatableNames`, `UpdateActivationEnvironment`, and implicit activation of an unowned but activatable name |
| `unique-activation.patch` | a service is spawned once however many callers ask at the same moment; the activation timeout is dbus-daemon's 25 s instead of 5 s |
| `wire-stats.patch` | an opt-in traffic census, free when off: with `$XDG_RUNTIME_DIR/busd-stats.on` present, busd writes the messages and deliveries it routed in each 5 s window to `$XDG_RUNTIME_DIR/busd-stats` |

`session.conf` contains only what busd parses: `<type>`, `<auth>EXTERNAL</auth>`, a
default `<listen>`, and `<servicedir>/usr/share/dbus-1/services</servicedir>`. No
`<policy>` is shipped. `.service` files are scanned **once, at busd startup** (images do not
grow `.service` files at run time), so a file dropped into a running session is never seen.
`User=` is parsed but not honoured: busd has no setuid helper, so every activated service
runs as the session user.

Two facts that cost time: busd's `tracing` output goes to **stdout**, so redirecting only
stderr captures none of it; and after editing a patch, `ports/busd/.work` must be removed,
because `build.sh` applies patches only when it first extracts the crate.

### The system bus is the session bus

LeandrOS runs no system broker. `start-cosmic-leandros` sets
`DBUS_SYSTEM_BUS_ADDRESS=unix:path=$XDG_RUNTIME_DIR/bus`, so zbus `Connection::system()`
reaches the session busd, and the "system" services below are activated there, as the
session user. Without the alias, `Connection::system()` fails at `connect()` and
cosmic-settings-daemon's theme watcher retries in a loop.

### The real system bus (dbus-daemon)

Since lane fp-bus a second, real system bus runs beside the session buses: Alpine's `dbus-daemon`
(packages `dbus`, `dbus-daemon-launch-helper`, [ports/alpine/world](../../ports/alpine/world)) supervised by
runit ([userland/svc/service/dbus](../../userland/svc/service/dbus/run); opt out with `dbus=0` on the kernel
command line). It listens on `/run/dbus/system_bus_socket`, drops to the `messagebus` user (uid/gid 106), enforces
`/usr/share/dbus-1/system.d` policy (default: nobody owns a name or calls a method unless a policy file says so) and
starts services from `/usr/share/dbus-1/system-services` as their `User=` through the setuid
`dbus-daemon-launch-helper` (root:messagebus 04750). This is the bus fprintd needs
(see the fingerprint-reader notes in [pc.md](../hardware/pc.md)); the COSMIC session still aliases `DBUS_SYSTEM_BUS_ADDRESS` to its session
busd, so the desktop facades above are unchanged. The `leandros-sysbus` PolicyKit1 facade is activatable here as root
(`ports/dbus/system-pkg`): it grants fprintd's `net.reactivated.fprint.device.verify`/`enroll` to any local uid
(resolved from the bus with `GetConnectionUnixUser` for `system-bus-name` subjects), everything else to root only.
`/bin/systembus-test` (runtests suite `sysbus`) checks the round trips, activation as a non-root user and the policy
denials. Alpine's own `dbus-run-session` and `session.conf` are dropped from the image: the session bus stays busd.

The **greeter** is the opposite case: `/etc/profile` and `greeter-env` *unset*
`DBUS_SYSTEM_BUS_ADDRESS`. cosmic-greeter calls `user_data_dbus()` against
`com.system76.CosmicGreeter` before it builds any window; that name belongs to
cosmic-greeter-daemon, which is not shipped. With the variable unset, `Connection::system()`
fails fast and the greeter falls back to reading `/etc/passwd`.

### System services: `leandros-sysbus`

[ports/sysbus](../../ports/sysbus/README.md) is one static-musl zbus binary; `argv[1]` picks
the service, and busd activates each from a `.service` file in
[ports/dbus/session-pkg/services](../../ports/dbus/session-pkg/services/).

| Name | What works | What refuses |
|---|---|---|
| `org.freedesktop.login1` | sessions, seat and user objects; idle and locked hints; inhibitors (`Inhibit` returns a pipe fd, released when the client closes it); `PowerOff`/`Reboot`/`Halt` forwarded to init; `Session.SetBrightness` on `/sys/class/backlight` and `leds` (see [Brightness](#brightness-keys-and-login1-setbrightness)); `Can*` say `"yes"` while init listens | `Suspend`, `Hibernate` and the other sleep states: `NotSupported` (`Can*` → `"na"`) |
| `org.freedesktop.locale1` | read side; `SetX11Keyboard` takes effect on the bus and is persisted best-effort (it only mirrors cosmic-comp's own xkb config) | `SetLocale` → `AccessDenied` when `/etc/locale.conf` is not writable by the session user |
| `org.freedesktop.UPower` | fed from `/sys/class/power_supply`: on a laptop `devices/battery_BAT0`, `line_power_AC`, an aggregating DisplayDevice, `OnBattery`, re-read every 10 s with `PropertiesChanged`; on a machine with no power_supply class (QEMU, a desktop PC) what upower reports there: no devices, `OnBattery` false, DisplayDevice `IsPresent` false. `WarningLevel` follows upower's defaults (low 20 %, critical 5 %, action 2 %; only while discharging with no charger; two readings in a row; no 0 % right after boot) from `lib/batpolicy`. The power-off at the action level is done by init, not by this service (see `userland/init` "Critical battery": 20 s grace, cancelled by the charger, then the normal orderly shutdown; the kernel's kacpid is a 60 s backstop). Consumers: cosmic-idle, cosmic-osd, cosmic-settings-daemon, Settings' Power page and the battery applet | no keyboard backlight (maximum 0) |
| power-profiles | claims both `org.freedesktop.UPower.PowerProfiles` and `net.hadess.PowerProfiles`; Settings' Power page shows three modes | a placeholder driver |
| `org.freedesktop.PolicyKit1` | authentication-agent registry, so cosmic-osd's agent registers | only root is authorised |
| `org.freedesktop.RealtimeKit1` | answers, so PipeWire does not warn three times per start | zero limits; `NotSupported` for every request |
| `org.freedesktop.timedate1` | Timezone, LocalRTC (false), CanNTP/NTP (false), TimeUSec, `ListTimezones`; `SetTimezone` writes `/etc/timezone` and the `/etc/localtime` symlink | `AccessDenied` as a normal user; `SetNTP(true)`, `SetLocalRTC(true)`, `SetTime` are `NotSupported`; zones validate against `/usr/share/zoneinfo` (Alpine `tzdata`, ~1.4 MB); `/etc/localtime` ships as a symlink to `UTC` |
| `org.freedesktop.PackageKit` | cosmic-store's backend, a PackageKit facade over apk: `CreateTransaction`; Transaction `Resolve`, `GetPackages`, `GetUpdates`, `SearchNames`, `GetDetails` (read-only `apk.static` as the session user), `RefreshCache`, `InstallPackages`, `RemovePackages`, `UpdatePackages` (through the set-user-ID helper `/usr/libexec/leandros-pk-helper`), signals `Package`, `Details`, `ItemProgress`, `ErrorCode`, `Finished`; `pkcon` is a client; appstream data is a build-time snapshot in `/var/lib/swcatalog` | Writes need root or the `wheel` group, else `ErrorCode` not-authorized (no polkit prompt); `InstallFiles` and `GetDetailsLocal` give `ErrorCode` not-supported; no repository operations; Flatpak goes through libflatpak, see [flatpak.md](flatpak.md) |
| `net.hadess.SwitcherooControl` | `GPUs` from `/sys/class/drm/card*` (driver name, Default on the first), `NumGPUs`, `HasDualGpu` = false | no PRIME environment: `Environment` is empty |
| `org.a11y.Bus` | `GetAddress` answers with the session bus address, so GTK/libcosmic stop waiting for the activation timeout; `org.a11y.Status` IsEnabled / ScreenReaderEnabled (false) | no at-spi registry or screen reader exists, so toolkits find no accessibility tree |

> PackageKit bus: LeandrOS has no separate system bus. cosmic-store dials `Connection::system()` (`DBUS_SYSTEM_BUS_ADDRESS`), which the greeter/session launcher aliases to the session busd, so the facade is activated there from `/usr/share/dbus-1/services/org.freedesktop.PackageKit.service` like every other system-name service (NetworkManager, login1, UPower). cosmic-store stays alive in the session (checked by `storesession.py`: alive after 60 s, appstream parsed, apps listed); its log carries only non-fatal Alpine appstream warnings (relative URLs) and portal `/proc/<pid>/root` AccessDenied for the colour scheme.

Anything that needs root fails with an error and never pretends to succeed.
`leandros-sysbus probe` exercises the services the way COSMIC components do and prints
PASS/FAIL lines (it never calls `PowerOff`/`Reboot`), which makes it the in-guest check;
`leandros-sysbus svc-test` is the compositor-free variant: it runs under `dbus-run-session` in the regress suite and checks, per line, the portal frontend (activation, Screenshot and FileChooser interfaces, the cosmic backend registered as activatable), timedate1, SwitcherooControl and the a11y bus, ending in `SVC_TEST pass=N fail=M`. `leandros-sysbus portal …` probes the portal; the `portalshot` suite runs `portal screenshot` in a live session, records the PermissionStore grant first (otherwise the Access dialog nobody answers headless gives response 2 after 25 s), and requires response 0 and a non-empty PNG at the returned URI. mkfs refuses to build an image whose staged
sysbus binary is missing or older than its sources, or whose `.service` `Exec=` names a
binary that is not there.

cosmic-settings' Region & language page also needs the iso-codes JSON
(the Alpine `iso-codes` package in [ports/alpine/world](../../ports/alpine/world)): locales-rs
fails with "No iso-codes json data found" before it even asks locale1.

### Shut Down and Restart

COSMIC's power dialog calls `login1.PowerOff`/`Reboot`, and the path from there is the
Linux one: login1 emits `PrepareForShutdown(true)` and forwards the request over
`/run/user/initctl` to init, which authorises it from the socket's `SO_PEERCRED` — uid 0, or
a peer whose ancestry or session reaches a login init supervises (logind's default
`allow_active` policy) — then sends `SIGTERM`+`SIGHUP`+`SIGCONT` to every process, waits up
to 5 s, `SIGKILL`s what is left, syncs, unmounts the other f2fs volumes, remounts `/`
read-only and calls `reboot(2)`. The kernel ends with ACPI S5 / `RESET_REG` on x86_64 and
PSCI `SYSTEM_OFF` / `SYSTEM_RESET` on aarch64, after writing a clean-unmount checkpoint on
every writable f2fs volume ([kernel/src/power.rs](../../kernel/src/power.rs)).

Measured on both arches: all processes gone in 54–58 ms after the click, QEMU exiting by
itself 0.5 s later, and the next boot logging `checkpoint ver N is a clean unmount` with
markers written just before the shutdown (unsynced) present. The initctl socket lives under
`/run/user` because sockets can only be bound on tmpfs here, and `/run/user` is root-only, so
the name cannot be squatted. `/bin/poweroff`, `/bin/reboot` and `/bin/halt` use the same
socket ([../userland/programs.md](../userland/programs.md)).

### Power off and restart from the greeter and as a user

Two separate faults made the buttons dead (lane powerctl). In the greeter, cosmic-greeter had been built `--no-default-features`, which compiles out its `logind` feature: the confirm handler of the Restart / Shut down dialog is `#[cfg(feature = "logind")]`, so confirming did nothing. It is now built with `--features logind`, and `userland/greeter-launch` runs the greeter under `dbus-run-session` with `DBUS_SYSTEM_BUS_ADDRESS` pointing at the greeter account's own bus (`$XDG_RUNTIME_DIR/bus` in uid 990's `/run/user/990`), so login1 is activated there as uid 990 under greetd. The earlier reason for leaving the bus unset (busd once never answered calls to unowned names) was fixed by `ports/busd/service-unknown-reply.patch`. For a regular user the D-Bus path already worked; what was missing was a client: `leandros-sysbus power <PowerOff|Reboot|Halt|CanPowerOff|CanReboot|CanHalt>` is a systemctl/loginctl-style login1 client, and `/bin/poweroff` as a non-root user with a bus in its environment execs it (the Linux way: systemctl to logind), otherwise it talks to init's socket as before. Init's authorisation is unchanged (peer credentials, ancestry reaching a supervised login).

### Brightness keys and login1 SetBrightness

cosmic-settings-daemon asks `login1.Session.SetBrightness` to change the backlight; login1 runs as the session user, and the VFS used to allow writes to sysclass attributes only for euid 0, so every write was `EACCES`. [`servers/vfs/src/sysclass.rs`](../../servers/vfs/src/sysclass.rs) now lets group `video` (gid 44) write `backlight/*/brightness` and nothing else: that attribute is stat'ed 0664 root:44, `max_brightness` and every other attribute stay root-only. On the HP EliteBook 840 G5 the PS/2 set-1 driver maps `E0 12` and `E0 17` to `KEY_BRIGHTNESSDOWN`/`KEY_BRIGHTNESSUP` (224/225); other unmapped scancodes are logged as `kbd: unmapped sc e0 xx dn|up` (at most 10 a second) so a new machine's keys can be found. The libudev shim enumerates `/sys/class/backlight` dynamically (empty when absent, as on aarch64 QEMU) and reads `brightness`, `max_brightness` and `type`. `busctl` (`call`, `--user`/`--system`, `-q`) is shipped for scripted D-Bus checks, for example the volume hotkey path. A real-laptop key press confirming that the compositor reacts is still pending; `permtest` covers the group rule but is not in the default regress.

### The panel and its applets

Five real applets ship — `CosmicPanel{Launcher,App,Workspaces}Button`, `CosmicAppletTiling`
and `CosmicAppletMinimize` — plus the stand-in clock (replaced by the real time applet where `cosmic-applets-panel` is staged), and, when the PipeWire port is staged,
`cosmic-applet-audio` (the panel's Sound icon). Eight applet processes run for the first
six, because `entries` is `["Panel", "Dock"]`: the two spaces resolve their plugin lists
independently, and two applets appear in both. **A name is not a process**, and reasoning
about "how many applets" as a count is what made an earlier diagnosis wrong (below).

**Panel config defaults** (lane panellate, 2026-11-18). The epoch-1.3.0 default schema lacks two keys the panel's config struct has, `padding_overlap` and `keep_style_on_maximize`. A missing key makes `CosmicPanelContainerConfig::load()` fail, and the panel then rewrites every key of both entries into `~/.config/cosmic` before it connects to Wayland: 9 to 14 s on x86_64 KVM with virgl, during which the first terminal was mapped before the Panel and Dock layer surfaces, which then took its keyboard focus and swallowed the first typing. `scripts/mkfs-f2fs-populated.py` now stages the code defaults (`0.5` and `false`) for any entry that lacks them. `ffsession --paneltrace` (opt-in) records the panel's Wayland timestamps and sampler period. A lone f2fs `fsync` no longer waits out the group-commit window, which cut a cosmic-config key write from 175 to 23 ms on x86_64 (lane cfgwrite);

Since lane cosapplets the unmodified upstream applets from cosmic-applets are staged too ([`ports/cosmic-applets-panel`](../../ports/cosmic-applets-panel): `build.sh` plus eight upstream `.desktop` files, and a build-all/mkfs hook that stages each binary together with its `.desktop`, or neither, with a WARNING): time (the real one replaces the stand-in clock's `.desktop`), battery, notifications, status-area, workspaces, input-sources, a11y and cosmic-app-list; lane deskmenu adds `cosmic-applet-power` (started exactly once per session) and the Bluetooth applet comes from lane cosmicbt (below). In an aarch64/virgl session the panel started time, battery, notifications, status-area, input-sources, a11y and app-list and each stayed up with no applet panic. Two honest caveats: the workspaces applet is staged but cosmic-panel's default config does not launch it (it needs a panel config entry), and the battery applet shows data only where UPower has some (above). In the power applet, Lock is a no-op (no locker exists), Suspend returns `NotSupported`, and log-out to the greeter is unverified on hardware.

**Bluetooth.** The Bluetooth applet and Settings page use the `org.bluez` shim over btd ([../servers/bluetooth.md](../servers/bluetooth.md#c-orgbluez-for-the-desktop-leandros-sysbus-bluez-portssysbussrcbluez)), D-Bus-activated on first use through `org.bluez.service`. `ports/cosmic-applet-bluetooth` builds unmodified upstream (bluer 0.17.4, linked against `libdbus-1.so.3` from `ports/libdbus`). Access is by group: `bluetooth` (gid 112, containing the desktop user) owns `btd.sock` and `/run/bluetooth/bthid.connect` as `root:bluetooth 0660`; `/run` is a tmpfs. Because the shim and the other sysbus services live in one shared binary, `leandros-sysbus` embeds a `leandros-sysbus-services:<subcommands>;` marker and mkfs refuses an image whose staged binary does not list every subcommand a `.service` names (a stale shared artifact otherwise looks like "service unknown").

**Other applications.** `cosmic-files`, `cosmic-edit`, `cosmic-store`, `cosmic-screenshot` and `cosmic-player` (staged, GStreamer from ports/gstreamer; plays with sound through the patched gst-plugin-pipewire 1.2.7 (see ports.md); the `.desktop` launches it with `env GST_PLUGIN_FEATURE_RANK=pipewiresink:PRIMARY` so `autoaudiosink` picks pipewiresink; aarch64 only) (epoch-1.3.0, gvfs and io-uring dropped; the store is built with `desktop,flatpak,logind,notify,packagekit,single-instance,wayland,wgpu,xdg-portal` against a libflatpak port, with no source patch; its distro backend is the PackageKit facade over apk described below, and its Flatpak backend lists Flathub apps) are staged with `.desktop` files and hicolor icons ([`ports/cosmic-apps`](../../ports/cosmic-apps)); Firefox has a `firefox.desktop` entry and icon, so it appears in the launcher. Launched by hand they need `WAYLAND_DISPLAY=wayland-1` exported (cosmic-panel hands its children a socket, not the variable); with that all three ran 15 s without a panic. The Print key is bound by cosmic-comp to the Screenshot action; the capture path through the portal and screencopy has not been verified.

**Flatpak** (lanes flatrun to flatstore, 2026-11-19 to 2026-11-23). The image ships the `flatpak` CLI and the real bubblewrap (a stand-in was removed), and the libflatpak port ships `xdg-dbus-proxy` and `flatpak-session-helper` ([`ports/libflatpak`](../../ports/libflatpak): `build.sh` stages the libflatpak closure from Alpine and merges its `-dev` files into the cross sysroot). `flatpak install` runs its triggers inside bwrap and `flatpak run` starts sandboxed apps on both architectures. Getting there took a run of kernel-semantics fixes found one failure at a time: bwrap's mount shapes (propagation changes with extra flags, `rbind` with a trailing slash, mounting from `/oldroot/proc/self/fd/N`, a bind-covered fd naming its mountpoint), `/proc/<pid>/root` of a live process resolving to `/` (as xdg-desktop-portal needs; not the target's own chroot), `EEXIST` rather than `EROFS` for creating an existing name on a read-only mount, `ENODATA` for xattrs of generated `/etc` files, `/proc/sys/kernel/random/boot_id` and `/proc/<pid>/ns`, `/dev/dri` inside the sandbox (so libdrm's `drmGetDevice2` works), and busd treating a destination-less call as addressed to the bus (xdg-dbus-proxy answers a filtered `StartServiceByName` that way; the client used to hang for 25 s). A network-free `flatpaktest` suite in `regress` installs from a local OSTree repo, runs a sandboxed app and uninstalls it. Flatpak GTK apps render on the GPU by default: GSK skips the CPU Vulkan device and uses `GskGLRenderer` on virgl and radeonsi. The in-guest Flathub appstream refresh (curl over HTTP/2, an OSTree pull, GPG verification, extraction) is verified.

**System Monitor, Initial Setup, wallpapers.** `cosmic-monitor` (no nvml) and `cosmic-initial-setup` (epoch-1.3.0) are built by `ports/cosmic-apps` and staged with their `.desktop`; Initial Setup is `NoDisplay` and its Autostart entry is not staged, so it never runs at first login (the image creates accounts itself) and is launched by hand. `ports/cosmic-wallpapers` stages the six other upstream wallpapers, downscaled to 1280x720 (about 1.2 MB), next to the Orion Nebula default in `/usr/share/backgrounds/cosmic/`. `/proc/stat` now reports real per-CPU busy/idle jiffies (idle = time in hlt/wfi), which the monitor's CPU graphs read.

How the panel finds an applet shapes the staging
([scripts/mkfs-f2fs-populated.py](../../scripts/mkfs-f2fs-populated.py)):

- cosmic-panel resolves each configured name to a `.desktop` file under
  `/usr/share/applications` and spawns its `Exec`. A name with no desktop file resolves to
  nothing and is **silently never spawned**, so binary and desktop file are staged together.
- `cosmic-panel-button` backs three names from one binary, taking the target's app id as
  `argv[1]`. It resolves that id to a *file* and panics if `<id>.desktop` is missing, so the
  launch targets' desktop files are staged even though no panel config names them.
- **A panel button wears its target's icon, not its own.** A missing icon is silent and
  shaped like success: libcosmic falls back to an empty SVG, the widget keeps its size, the
  dock lays out around it, and zero pixels are painted — identical to "the applet never
  started". The staging therefore cross-checks every `Icon=` name against the staged themes
  and warns on a miss.
- The clock is `leandros-applet`, a ~230-line dependency-free `wl_shm` client staged under
  `com.system76.CosmicAppletTime.desktop`. It exists because cosmic-panel renders nothing
  while it has no content (`actual_size <= 20` early-returns), which is what kept the first
  desktop's bar invisible; the real time applet was not needed to prove the panel.
- The panel applets stay on iced's tiny-skia renderer: they are clients of cosmic-panel's
  embedded Wayland server, which only offers `zwp_linux_dmabuf_v1` if its GLES renderer
  already exists when the display is bound at startup.

`cosmic-applet-minimize` is a 1×1 hidden surface with zero toplevels when no windows are
open; that is upstream design, not a bug.

Un-hide is verified by `runtests.py <arch> <tag> --suite minimize` (`minimizetest.py`): it
minimizes cosmic-term with `mintest min` (zcosmic_toplevel_manager; cosmic-comp has no other
minimize path, and ignores `xdg_toplevel.set_minimized`), then clicks the dock's last entry,
placed from the Dock layer surface and input region in the panel's wire trace, and checks
`zcosmic_toplevel_info` (`minimized` cleared, `activated` set) and that typing reaches the window.

### The launcher backend

`cosmic-launcher` talks to [pop-launcher](../../ports/pop-launcher/README.md) over piped JSON
on stdin/stdout. pop-launcher (`a332a3a`, v1.2.7, the exact revision `cosmic-launcher` pins
— the wire protocol is a serde enum with no version field) is built unmodified. One multicall
binary serves the service and every plugin by `argv[0]`; the plugins are **hardlinks**
rather than upstream's symlinks, so `execve` needs no symlink resolution. Two plugins are
staged: `desktop_entries` (the launcher's core function) and `cosmic_toplevel` (window
switching over cosmic-comp's toplevel-info protocol). The others are left out because
their runtimes are absent (`qalc`, PulseAudio, `xdg-open`, `fd`, …).

Before it was staged, the launcher window opened and every query returned an empty list.
`desktop_entries` also asks the system bus for `net.hadess.SwitcherooControl` before it
serves its first search; busd's `ServiceUnknown` reply is what makes that return at once
instead of hanging the plugin.

### The desktop portal

[ports/portal](../../ports/portal/) ships `org.freedesktop.portal.Desktop`:

- **Frontend:** the `xdg-desktop-portal-leandros` package (xdg-desktop-portal 1.22, from the
  public `forain/leandros-apk` repository: Alpine's build plus a fix for a Camera-teardown crash
  where a PipeWire loop was freed while the main thread held its recursive mutex) and
  `xdg-permission-store`, installed in a container of the target architecture (Alpine 3.24) and
  ELF-fixed like the Firefox port (libc soname rewrite, the `__stack_chk_guard` shim). Its GLib
  closure is about 9 MB. Repackaging was chosen over cross-building a GLib C stack.
- **Backend:** `xdg-desktop-portal-cosmic`, cross-built **unmodified** from the pinned
  cosmic-epoch with the same toolchain as the rest of COSMIC (GLib/GIO taken from Alpine's
  `glib-dev`, because the portal hardcodes cosmic-files' `gvfs` feature).
- **Interfaces:** Access, FileChooser, Screenshot and Settings. ScreenCast is advertised
  only when the real PipeWire port is staged (its `cosmic.portal` overrides the portal
  port's ScreenCast-less copy); with it, a ScreenCast stream delivered 46–47 fps at full
  resolution on both arches.
- **Activation order:** the frontend's `.service` runs `/usr/libexec/xdg-desktop-portal-launch`, which first
  activates the cosmic backend with `leandros-sysbus activate org.freedesktop.impl.portal.desktop.cosmic 100`
  (a 100 s wait) and then execs the frontend. 1.22 makes one synchronous call to the backend at start-up with
  GDBus's 25 s timeout and, on a miss, never exports Screenshot, camera or location; on aarch64 under TCG the
  backend needs 18-34 s to claim its name (about half of the boots). If the backend is not up after 100 s the
  frontend starts anyway, so the other portals still work.
- **Not shipped:** `xdg-document-portal`, which needs FUSE; host applications get plain
  `file://` URIs.

Bring-up found three bugs, all fixed outside COSMIC: the VFS had no `/proc/<pid>/root`
(xdg-desktop-portal opens it on every call to look for `.flatpak-info`, so every call was
refused); busd spawned an activated service once per concurrent caller (two frontends and
two 60 MB backends during the login storm); and the 5 s activation timeout was shorter than
the frontend's own start under load.

## Design decisions

### busd answers `ServiceUnknown`

A D-Bus call to a name nobody owns used to be dropped with a `warn!` and no reply, and
neither side has a timeout — so every libcosmic application blocked forever in a D-Bus probe
before it ever drew. This was recorded for a long time as "libcosmic/iced cannot render".
The toolkit was fine: `cosmic-settings` wrote 1775 bytes of log and then nothing for 75 s,
with `WAYLAND_DEBUG=1` producing not one line, because it had never opened a Wayland
connection ([m15](../../artifacts/notes/m15-libcosmic-single-instance/README.md)). A census
of one boot found **ten** distinct unowned names addressed in the first ten seconds, only
four of them single-instance probes
([m17](../../artifacts/notes/m17-servicename-census-20260808/README.md)).

The fix — reply `ServiceUnknown` — then spent a wave unapplied, and the reason was never in
busd. Unblocking four autostarted components took the kernel's 64-bucket IPC port table over
its ceiling; the resulting `ENOMEM` from a `stat` of `/usr/share/X11/xkb` made
`xkb_context_new` return `NULL`, which SCTK dereferenced at `0x880`. It was first recorded as
a failed `calloc`. Holding the busd binary constant and moving only the kernel's
`LIVE_BUCKETS` is the control that separates the two:

| kernel | panel bar + clock | `CR2=0x880` deaths |
|---|---|---|
| `LIVE_BUCKETS = 64` | gone | 1, then the session wedged |
| `LIVE_BUCKETS = 512` | present, clock ticking, all 9 screenshots | 0 |

That is the origin of the project rule that an errno must name its own cause
([../overview/design-principles.md](../overview/design-principles.md)), and of
`ipc/src/port.rs`'s fixed bucket table, since replaced by a growable slab ([../kernel/ipc.md](../kernel/ipc.md)).

### Activation, not just answers

`ServiceUnknown` made absent services fail fast; activation (`84ec91a`, shipped and booted
2026-08-10) made the present ones start on demand. Activation was implemented in busd rather
than by starting every service eagerly from the launcher because COSMIC addresses these
names lazily and the portal backend alone is a 60 MB iced runtime: a session that never opens
a file chooser should not pay for one. The "spawn once" and 25 s rules came from measuring the
login storm, where several applications ask for the portal in the same millisecond.

### Services as the session user, refusing honestly

With no system bus and no setuid helper, login1 and friends run as the session user. The
alternative — a privileged system broker — was not built; instead each service does what an
unprivileged process can, and refuses the rest with the D-Bus error a real service would
give. The one operation that genuinely needs root, powering off, is delegated to init, which
already is root and already knows which processes belong to a local login.

### The applet "ceiling" that was one listening socket

The recorded hypothesis was "more than ~4 concurrent applets kills the panel", with
descriptor exhaustion as the suspect and a count bisect as the next step. The working and
failing sets in fact differed qualitatively: `CosmicAppletTiling` and `CosmicAppletMinimize`
carry `X-HostWaylandDisplay=true`, which makes cosmic-panel hand them a privileged socket via
`wp_security_context_v1.create_listener`. That request marshals a *listening* `AF_UNIX`
socket, and libwayland dups every fd it marshals. `dup()` of a listening socket returned
`EINVAL`, and SCM_RIGHTS could not carry socket fds at all; a marshalling failure poisons
libwayland's whole connection, so the panel exited and the bar vanished. Both are fixed in
`servers/net`; the tiling applet then also needed `fork_dup` to keep `UnixPendingAccept` fds
and more f2fs open files (`0f56aab`, `cdd613e`), and the clock started ticking once a nested
epoll fd stopped reading as `POLLNVAL` (`4085b7f`)
([item 9b](../../artifacts/notes/item9b-applet-spawn.md)).

Later, five `cosmic-panel-button` instances starting in lockstep hung in
`pthread_cond_wait` because private futexes were keyed by address alone and the instances
share identical stack and libc addresses: one process's `FUTEX_WAKE` claimed another's
waiter, 33–50 times per session. Private futexes are now keyed by thread group, as Linux
keys them by `(mm, addr)` (`a19267d`,
[lane-applets](../../artifacts/notes/lane-applets-2026-09-24.md)).

### The historical "busd wedge"

[ports/busd/README.md](../../ports/busd/README.md) still carries an investigation titled "W1
is a userspace tokio-runtime wedge". That verdict was later overturned: a per-thread kernel
syscall trace showed busd servicing the real cosmic-comp end to end and parking normally; the
"wedge" was a capture confound (heavy compositor output stalling the serial line under HVF)
on top of kernel bugs that were real and fixed along the way (the poll-deadline lost wake,
the timed-futex wake race, `accept4` flags). Read that section as history.

## Limitations & open work

- No document portal (needs FUSE): one `unknown destination
  org.freedesktop.portal.Documents` warning per login.
- Not implemented: `locale -a` (so "Add language" lists nothing); `SetLocale` as a normal user is
  `AccessDenied`.
- logind "block" inhibitors for shutdown are not enforced; Ctrl-Alt-Del does not reach init;
  sleep states are unsupported.
- The screenshot permission is per-user state in `xdg-permission-store`, so the first
  non-interactive screenshot asks once (upstream behaviour).
- cosmic-session's launch-pad output queue is unbounded upstream; init contains it with the
  rotating log and the memory-pressure guard rather than fixing it.

See [limitations.md](limitations.md) for the full list.

## Code & tests

| Where | What |
|---|---|
| [artifacts/m6-session-data/start-cosmic-leandros](../../artifacts/m6-session-data/start-cosmic-leandros) | the session launcher |
| [ports/busd/](../../ports/busd/) | busd recipe and patches |
| [ports/dbus/session-pkg/](../../ports/dbus/session-pkg/) | `dbus-run-session`, `session.conf`, `.service` files |
| [ports/sysbus/src/](../../ports/sysbus/src/) | the system services and the `probe` client |
| [ports/portal/](../../ports/portal/), [ports/pipewire/](../../ports/pipewire/) | portal and PipeWire staging |
| [userland/dbusprobe](../../userland/dbusprobe/src/main.rs) | raw-wire D-Bus client for activation and the `ServiceUnknown` fast path |
| [userland/scmtest](../../userland/scmtest/src/main.rs) | the socket semantics cosmic-session's handshake needs |
| [userland/spawnwedge](../../userland/spawnwedge/) | the musl thread/fork lock hand-off that wedged cosmic-comp's first keybinding spawn |
| [ipc/src/port.rs](../../ipc/src/port.rs) | `LIVE_BUCKETS` |

## See also

- [README.md](README.md), [login.md](login.md), [limitations.md](limitations.md)
- [../audio.md](../audio.md) — the PipeWire server and the virtio-snd path
- [../kernel/threads-and-futex.md](../kernel/threads-and-futex.md) — futex keying
- [../servers/networking.md](../servers/networking.md) — AF_UNIX, SCM_RIGHTS, `shutdown(2)`
- [../userland/ports.md](../userland/ports.md)

## Audio applet and Workspaces applet (cosapplets2, 2026-10-30)

`cosmic-applet-audio` (unmodified, built by `ports/cosmic-applets-panel/build.sh`) does not speak
PulseAudio: it talks varlink to cosmic-settings-daemon's audio server (native PipeWire), which
the image already runs. `cosmic-applet-minimize` and `cosmic-applet-tiling` were already staged.
Upstream's default `plugins_wings` names the Workspaces button, not the Workspaces applet, so the
image stages a system default `/usr/share/cosmic/com.system76.CosmicPanel.Panel/v1/plugins_wings`
(`ports/cosmic-applets-panel/panel_plugins_wings`) = upstream's list plus `CosmicAppletWorkspaces`.
