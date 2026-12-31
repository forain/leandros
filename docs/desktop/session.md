# The COSMIC session

After a login, `start-cosmic-leandros` brings up a session bus, PipeWire and
`cosmic-session`, which supervises the compositor, the panel and the rest of COSMIC. The
services that systemd, logind, UPower, NetworkManager and others provide on a Linux
distribution are provided here by one program, `leandros-sysbus`, started on demand by the
bus. All of it works on both architectures.

| Piece | Where it comes from | Role |
|---|---|---|
| `start-cosmic-leandros` | [artifacts/m6-session-data/start-cosmic-leandros](../../artifacts/m6-session-data/start-cosmic-leandros) | replaces upstream's bash and systemd `start-cosmic` |
| `dbus-run-session` + `busd` | [ports/dbus/session-pkg](../../ports/dbus/session-pkg/), [ports/busd](../../ports/busd/) | the session bus, with `.service` activation |
| `cosmic-session` | Alpine's package, unmodified | supervisor of the session |
| `leandros-sysbus` | [ports/sysbus](../../ports/sysbus/) | the system services ([below](#system-services-leandros-sysbus)) |
| xdg-desktop-portal | packages; configuration in [ports/portal](../../ports/portal/) | `org.freedesktop.portal.Desktop` with the COSMIC backend |
| PipeWire | [ports/pipewire](../../ports/pipewire/) | audio, ScreenCast streams ([../audio.md](../audio.md)) |
| `pop-launcher` | Alpine's package | the search backend of `cosmic-launcher` |

## How it works

### The launcher

[`start-cosmic-leandros`](../../artifacts/m6-session-data/start-cosmic-leandros) is a POSIX
`sh` script (the shell is brush: no bashisms, no FIFOs). In order, it:

1. sets `XDG_RUNTIME_DIR` (`/run/user/<uid>`), `HOME` and the four `XDG_*_HOME`
   directories; cosmic-config fails without them;
2. on the first login creates `Desktop`, `Documents`, `Downloads`, … and writes
   `user-dirs.dirs`, as `xdg-user-dirs-update` does (an existing file is left alone);
3. sets `PATH` to cover `/bin` (cosmic-session starts its children by bare name) and names
   everything the script itself starts by absolute path;
4. sets `DBUS_SYSTEM_BUS_ADDRESS` to the session bus ([below](#the-system-bus-is-the-session-bus));
5. forces the KMS backend (`COSMIC_BACKEND=kms`, `COSMIC_RENDER_DEVICE=226:0`, `DISPLAY`
   and `WAYLAND_DISPLAY` unset), sources `/bin/gpu-env` and exits 78 when there is no GPU
   renderer ([README.md](README.md#rendering));
6. sets `COSMIC_DISABLE_OVERLAY_SCANOUT=1` and `COSMIC_DISABLE_SYNCOBJ=1`. It does not set
   `COSMIC_DISABLE_DIRECT_SCANOUT` (in smithay that also turns the cursor plane off) and
   leaves `SMITHAY_USE_LEGACY` unset (only the atomic path can program a cursor plane);
7. starts PipeWire once per runtime directory, unless `LEANDROS_NO_PIPEWIRE=1`;
8. sends the output of the session and of all programs that inherit it to
   `$XDG_RUNTIME_DIR/cosmic-session.log` ([below](#the-session-log));
9. execs `dbus-run-session -- /bin/cosmic-session /bin/cosmic-comp --no-xwayland`.

Under greetd the same environment arrives through `/etc/profile`, and `gpu-env` does not
probe a second time. `sh /bin/start-cosmic-leandros` from a root shell starts a session by
hand; while the greeter runs, such a compositor never gets DRM master on VT 1.

### The session log

`leandros-sysbus logrun` ([`logrun.rs`](../../ports/sysbus/src/logrun.rs)) writes
`cosmic-session.log`, mode 0600, in the user's runtime directory. The file holds at most
4 MiB (`LEANDROS_SESSION_LOG_MAX`, in bytes; a value that is no number means the default),
one older part is kept as `.1`, and a new session starts a new file. The directory is in
memory, so nothing survives a reboot. Without `leandros-sysbus` the script keeps the log
itself with the same limit and drops what comes after it.

It holds what the programs report at the level of `RUST_LOG` (default `info`), with the
questions PAM asks but not the answers: what is typed is not logged.

### cosmic-session's choreography

`cosmic-session` is a [launch-pad](https://github.com/pop-os/launch-pad) process manager.
Without `/run/systemd/system` its systemd calls are logged warnings.

- **One readiness gate.** cosmic-comp is started first with `COSMIC_SESSION_SOCK`, one end
  of a socket pair, and cosmic-session waits until the compositor sends `WAYLAND_DISPLAY`
  over it. Nothing else in the session sleeps or polls.
- **Four children are required**: cosmic-comp, cosmic-settings-daemon,
  cosmic-notifications and cosmic-panel. Without one of these programs the session ends;
  the others (cosmic-bg, -osd, -launcher, -app-library, -workspaces, -files-applet, -idle)
  may be missing.
- **notifications and panel** share a socket pair and restart each other.
- **A child's stderr reaches the log only through cosmic-session.** When cosmic-session
  dies, the log goes quiet although the desktop keeps running.
- **A session cgroup.** sshd, greetd and `/bin/login` each put their session into
  `/sys/fs/cgroup/user.slice/user-<uid>.slice/session-<id>.scope`, owned by the user. On
  failure the session stays in its parent's cgroup.

The socket behaviour this depends on (`F_SETFD` on sockets, one inode per `memfd_create`,
`shutdown(SHUT_WR)` as a half-close) is guarded by `userland/scmtest`.

### busd

[busd](https://github.com/dbus2/busd) 0.5.0, a D-Bus broker in Rust from the zbus authors,
is the session bus. `dbus-run-session` is a shell script that starts busd on
`$XDG_RUNTIME_DIR/bus`, waits for it and exports `DBUS_SESSION_BUS_ADDRESS`.

`build.sh` applies the patches in name order:

| Patch | What it does |
|---|---|
| `current-thread-runtime.patch` | a single-threaded tokio runtime |
| `missing-destination-is-bus.patch` | a call without a destination is addressed to the bus, as the D-Bus specification says. xdg-dbus-proxy asks that way, so a Flatpak program's call to a name outside its policy gets its error at once |
| `service-unknown-reply.patch` | a call to a name nobody owns is answered with `ServiceUnknown` instead of dropped |
| `start-service-activation.patch` | activation from `.service` files: `StartServiceByName`, `ListActivatableNames`, `UpdateActivationEnvironment`, and a message to an unowned name that can be started |
| `unique-activation.patch` | a service is started once, however many callers ask at the same moment |
| `wellknown-sender-unowned.patch` | a match rule whose well-known `sender` has no owner matches nothing, as in dbus-daemon |
| `wire-stats.patch` | with the file `$XDG_RUNTIME_DIR/busd-stats.on` present, busd writes what it routed in each 5 s to `$XDG_RUNTIME_DIR/busd-stats` |
| `zactivation-child-alive.patch` | a started service is waited for as long as its process lives, at most 120 s; a failed start is reported with dbus-daemon's error names |
| `zpending-calls.patch` | a call whose callee leaves the bus is answered with `NoReply` (a backport from busd 0.6.0; drop it with that version). At most 50000 calls of one caller wait on one callee |

Why these: without an answer for an unowned name, and with no time limit on either side,
every libcosmic program blocked in a D-Bus probe before it drew anything. Activation is
lazy because COSMIC asks for these names lazily and the portal backend alone is a 60 MB
program; "start once" exists because several programs ask for the same service in the
same millisecond during login.

`session.conf` contains only what busd reads: `<type>`, `<auth>EXTERNAL</auth>`, a
`<listen>` and `<servicedir>/usr/share/dbus-1/services</servicedir>`. Things to know:

- `.service` files are read once, when busd starts.
- `User=` is not honoured: every activated service runs as the session user.
- busd logs to stdout, not stderr.
- After a change to a patch remove `ports/busd/.work`; patches are applied only when the
  crate is first unpacked.
- [ports/busd/README.md](../../ports/busd/README.md) still contains an early investigation
  of a "tokio runtime wedge". Its conclusion was wrong: busd worked, and the causes were
  kernel faults that have been fixed since.

### The system bus is the session bus

`start-cosmic-leandros` sets `DBUS_SYSTEM_BUS_ADDRESS=unix:path=$XDG_RUNTIME_DIR/bus`. A
program that asks for the system bus therefore reaches the session's busd, and the
"system" services below are started there, as the session user.

In the greeter, `/etc/profile` and `greeter-env` unset the variable for the compositor,
and `greeter-launch` points it at the greeter account's own bus. cosmic-greeter asks
`com.system76.CosmicGreeter` (cosmic-greeter-daemon, not shipped) for user data, gets
`ServiceUnknown` at once and reads `/etc/passwd` instead.

### The real system bus (dbus-daemon)

A real system bus runs beside the session buses: Alpine's `dbus-daemon` under runit
([userland/svc/service/dbus](../../userland/svc/service/dbus/run); `dbus=0` on the kernel
command line turns it off). It listens on `/run/dbus/system_bus_socket`, runs as
`messagebus` (uid 106), enforces the policy in `/usr/share/dbus-1/system.d` (nobody owns a
name or calls a method unless a policy file allows it) and starts services from
`/usr/share/dbus-1/system-services` as their `User=` through the set-user-ID
`dbus-daemon-launch-helper`.

It serves what cannot run as the session user:

- **fprintd**, the fingerprint service ([login.md](login.md#using-it)).
- **udisks2 and the gvfs volume monitors**: a USB stick or card appears in cosmic-files and
  a click mounts it below `/run/media/<user>`
  ([block devices](../servers/block-devices.md),
  [ports/udev](../../ports/udev/README.md)). eudev's `udevd` runs as a runit service
  (`udev=0` turns it off).
- **PolicyKit1** (`leandros-sysbus polkit`, as root): it allows mounting removable media
  and fprintd's `verify` and `enroll` to a user whose process belongs to the active local
  session (init knows the sessions), and everything else to root only.

Clients such as `pam_fprintd` trust a service by its name and do not ask who owns it, so the
policy protects the names, also while a service is not running. Only root or the service's own
account may take one, apart from applet names under `com.system76.CosmicSettings.Applet`, which
no login uses. A new policy file must not change that. `net.reactivated.Fprint.leandros.conf`
adds that only the service's owner sends the signals of `net.reactivated.Fprint.Device`, and only
the bus those of `org.freedesktop.DBus`.

`sudo` and `su` find the bus at its fixed path: libbasu, the module's bus library, reads the
address variables with `secure_getenv`, which gives nothing to a set-user-ID program.
`fprint-login-test` (suite `lockbus`) checks the names, the signals and the address.

`/bin/systembus-test` (suite `sysbus`) checks round trips, activation as a non-root user
and the policy denials; suite `udisks` checks removable media, and `udevhot` a USB
keyboard plugged into a running session.

### Lock screen

Super+Escape, the panel's Lock entry, `loginctl lock-session` and cosmic-idle (after the screen
went off) lock the session. The parts:

| Part | What it does |
|---|---|
| `/usr/bin/loginctl` | `leandros-sysbus loginctl`: what `system_actions` runs for Super+Escape and idle; lock and unlock only |
| login1 (`leandros-sysbus login1`) | sends `Session.Lock`; the panel calls it directly over D-Bus |
| `/bin/cosmic-greeter` | the greeter's binary run by the session user is the lock screen; cosmic-session starts it and restarts it |
| `/etc/pam.d/cosmic-greeter` | the finger (if `fprint-login enable` is on), else the password (`unix_chkpwd`) |
| `net.reactivated.Fprint` on the session bus | `leandros-sysbus fprint`, a relay to fprintd on the real system bus, one connection per client; it passes on signals of the owner of fprintd's name only, takes the news that a client has left from the bus itself only, and allows 16 clients and 64 open calls per client |
| `XDG_SESSION_ID=c1` | set by `start-cosmic-leandros`, which also removes a lock file left by an earlier session |

The compositor holds the lock (ext-session-lock): if the lock screen dies, the outputs stay
covered, and the restarted one finds its file in `$XDG_RUNTIME_DIR` and takes the lock over.

What it protects: the screen and the keyboard of an unattended session against a person in front
of the machine. What it does not: programs already running as the session user (they can ask
login1 to unlock, as with systemd-logind, or take the name of one of these services on their own
session bus while the service is not running), root, remote logins of the same user, the text consoles, and the disk, which is not
encrypted by locking. login1 refuses to unlock for a program with a mount or user namespace of its
own: a Flatpak app, also through its bus proxy, or a container; and for a caller whose process has
ended. A `leandros-sysbus` service that runs keeps its name: no other client can replace it. The `lockscreen` suite checks the
lock (GPU host; no finger), and `lockbus` the bus services alone.

### System services: `leandros-sysbus`

[ports/sysbus](../../ports/sysbus/README.md) is one static program; `argv[1]` picks the
service, and busd starts each from a `.service` file in
[ports/dbus/session-pkg/services](../../ports/dbus/session-pkg/services/).

| Name | What works | What is refused or missing |
|---|---|---|
| `org.freedesktop.login1` | sessions, seat and user objects; idle and locked hints; inhibitors (`Inhibit` returns a pipe, released when the client closes it); `PowerOff`, `Reboot`, `Halt` through init; `Session.SetBrightness` | `Suspend`, `Hibernate` and the other sleep states: `NotSupported` (`Can*` answer `na`); "block" inhibitors for shutdown are accepted but not enforced |
| `org.freedesktop.locale1` | reading; `SetX11Keyboard` | `SetLocale` is `AccessDenied` when the user cannot write `/etc/locale.conf` |
| `org.freedesktop.UPower` | batteries and chargers from `/sys/class/power_supply`, read every 10 s; `OnBattery`; a DisplayDevice; `WarningLevel` ([below](#battery-levels)); `KbdBacklight` where `/sys/class/leds` has a `*kbd_backlight*` LED | on a machine without a battery: no devices, as upower reports there |
| `org.freedesktop.UPower.PowerProfiles`, `net.hadess.PowerProfiles` | Settings shows three modes | a placeholder: the mode changes nothing |
| `org.freedesktop.PolicyKit1` | the registry of authentication agents (only cosmic-osd may register: no other program, none in a sandbox, none whose process has ended); the password dialog of the PackageKit facade | on the session bus only root is authorised |
| `org.freedesktop.RealtimeKit1` | answers, so PipeWire does not warn | zero limits; every request is `NotSupported` |
| `org.freedesktop.timedate1` | `Timezone`, `TimeUSec`, `ListTimezones`; `SetTimezone` writes `/etc/timezone` and the `/etc/localtime` link | `AccessDenied` as a normal user; `SetNTP(true)`, `SetLocalRTC(true)`, `SetTime` are `NotSupported` |
| `org.freedesktop.PackageKit` | cosmic-store's package backend over `apk` ([flatpak.md](flatpak.md#the-packagekit-facade)) | `InstallFiles`, `GetDetailsLocal`, repository operations |
| `org.freedesktop.NetworkManager` | the network applet and Settings > Network, over [`/dev/netctl`](../servers/netctl.md) | changes need membership of `netdev` |
| `org.bluez` | the Bluetooth applet and Settings > Bluetooth, over [btd](../servers/bluetooth.md) | needs membership of `bluetooth` |
| `net.hadess.SwitcherooControl` | `GPUs` from `/sys/class/drm/card*`, `NumGPUs`, `HasDualGpu` = false | no PRIME environment |
| `org.a11y.Bus` | `GetAddress` answers with the session bus address, so toolkits do not wait for a timeout | no at-spi registry, no screen reader |

Anything that needs root fails with the D-Bus error a real service would give; nothing
pretends to succeed.

Other subcommands and tools:

| Command | What it does |
|---|---|
| `leandros-sysbus probe` | calls the services the way COSMIC does and prints PASS/FAIL lines (never `PowerOff` or `Reboot`) |
| `leandros-sysbus svc-test` | the same without a compositor, under `dbus-run-session`; ends in `SVC_TEST pass=N fail=M` (in suite `regress`) |
| `leandros-sysbus portal …` | probes the portal; `portal screenshot` takes a screenshot |
| `leandros-sysbus power <PowerOff\|Reboot\|Halt\|CanPowerOff\|CanReboot\|CanHalt>` | a login1 client, as `systemctl poweroff` is on Linux |
| `leandros-sysbus activate NAME SECONDS` | starts a service and waits for its name |
| `busctl call`, `--user`/`--system`, `-q` | scripted D-Bus calls (`/usr/bin/busctl`); replies are printed as systemd's `busctl` prints them |
| `/usr/libexec/leandros-seat` | the seat process of a login with `seat=1` ([../servers/tty-and-vt.md](../servers/tty-and-vt.md)) |

The image build refuses an image whose `leandros-sysbus` is older than its sources, lacks
a subcommand that a `.service` file names, or whose `Exec=` names a program that is not
there.

### Battery levels

`lib/batpolicy` holds one policy for three users: UPower reports the level, init powers
the machine off, and the kernel is the backstop.

| Charge | Level | What happens |
|---|---|---|
| 20 % or less | low | COSMIC shows its notification |
| 10 % or less | critical | COSMIC warns as critical |
| 5 % or less | action | after 20 s init starts the normal shutdown; a charger cancels it |

The levels count only while the machine discharges with no charger online. A worse level
needs two equal readings in a row, a 0 % reading in the first two minutes after boot is
ignored, and the power-off needs five usable readings in a row. If the level has been held
for 60 s and no shutdown has started, the kernel signals init, powers off
itself when init does not, and 30 s later cuts the power without a sync. (upower's own defaults are 20, 5 and 2 %.) Suite `batlow`.

### Shut Down and Restart

COSMIC's power dialog calls `login1.PowerOff` or `Reboot`. login1 emits
`PrepareForShutdown(true)` and passes the request over the socket `/run/user/initctl` to
init. init authorises it from the socket's peer credentials: root, or a process that
belongs to a local login that init supervises (logind's `allow_active`). Then it sends `SIGTERM`, `SIGHUP` and `SIGCONT` to every process, waits
up to 5 s, kills what is left, syncs, unmounts the other volumes, remounts `/` read-only
and calls `reboot(2)`. The kernel writes a clean checkpoint on every writable f2fs volume
and ends with ACPI S5 or a reset on x86_64, PSCI on aarch64
([kernel/src/power.rs](../../kernel/src/power.rs)).

- The socket is in `/run/user` because only root can create entries there.
- `/bin/poweroff`, `/bin/reboot` and `/bin/halt` use the same socket. As a normal user
  with a session bus they call `leandros-sysbus power` instead
  ([../userland/programs.md](../userland/programs.md#in-tree-programs)).
- The greeter's Restart and Shut down buttons work the same way: cosmic-greeter is built
  with its `logind` feature and has a bus of its own on which login1 is started.
- Over ssh a normal user is refused: that is not a local session.
- Ctrl-Alt-Del on a text console restarts the machine through init.

Suite `powerctl` checks the three cases; `cad` checks Ctrl-Alt-Del.

### Brightness keys and login1 SetBrightness

cosmic-settings-daemon changes the backlight through `login1.Session.SetBrightness`.
login1 runs as the session user, so the VFS lets group `video` (gid 44) write
`/sys/class/backlight/*/brightness` and nothing else
([servers/vfs/src/sysclass.rs](../../servers/vfs/src/sysclass.rs)). On the HP EliteBook
840 G5 the keyboard driver maps `E0 12` and `E0 17` to `KEY_BRIGHTNESSDOWN` and
`KEY_BRIGHTNESSUP`; unmapped scancodes are logged as `kbd: unmapped sc e0 xx dn|up`, so the
keys of a new machine can be found. The libudev shim lists `/sys/class/backlight`.

### The panel and its applets

The applets are Alpine's `cosmic-applets` and `cosmic-panel` packages, unmodified: the
panel buttons (launcher, app library, workspaces), tiling, minimize, time, audio, battery,
network, Bluetooth, notifications, status area, input sources, accessibility, app list,
workspaces and power. The panel has two entries, `Panel` and `Dock`; each has its own
plugin list, and an applet can be in both.

What the image changes:

- **`plugins_wings`.** Upstream's default list names the Workspaces button, not the
  Workspaces applet, so the image ships its own list
  ([`ports/cosmic-applets-panel/panel_plugins_wings`](../../ports/cosmic-applets-panel/panel_plugins_wings))
  as `/usr/share/cosmic/com.system76.CosmicPanel.Panel/v1/plugins_wings`.
- **Two missing configuration keys.** The packaged defaults lack `padding_overlap` and
  `keep_style_on_maximize`. Without them the panel rewrites its whole configuration before
  it connects to Wayland, which delays it by seconds, so the image build adds the code's
  defaults (`0.5` and `false`).
- **Initial Setup** has a hidden autostart entry and never runs at the first login (the
  image creates the accounts); it can be started by hand.

How the panel finds an applet decides what must be in the image:

- The panel resolves each configured name to a `.desktop` file in
  `/usr/share/applications` and starts its `Exec`. A name without a desktop file is never
  started, and nothing says so.
- `cosmic-panel-button` serves three names from one program and takes the target's app id
  as `argv[1]`; it panics when `<id>.desktop` is missing.
- A panel button shows its target's icon. A missing icon paints nothing and looks like an
  applet that never started, so the image build checks every `Icon=` name against the
  staged themes and warns.
- A panel without content draws nothing at all: when every applet fails, the bar is
  invisible.
- Applets render with iced's CPU renderer (tiny-skia): they are clients of the panel's
  embedded Wayland server, which offers no dmabuf protocol to them.
- `cosmic-applet-minimize` is a hidden 1×1 surface while no window is minimized.

What stands behind the applets:

| Applet | Backend |
|---|---|
| audio | cosmic-settings-daemon's audio server on PipeWire (not PulseAudio) |
| battery | UPower; shows data only where the kernel has a battery |
| network | the NetworkManager service |
| Bluetooth | the `org.bluez` service over btd; the user must be in group `bluetooth` ([../servers/bluetooth.md](../servers/bluetooth.md)) |
| power | login1: Shut down and Restart work; Lock starts the [lock screen](#lock-screen); Suspend is `NotSupported` |

Programs started by hand from a shell need `WAYLAND_DISPLAY=wayland-1`. The Print key
takes a screenshot through the portal (suite `portalshot`). The suite `minimize`
(`minimizetest.py`) minimizes cosmic-term, clicks its dock entry and checks that the window
is back and takes typing. 

### The launcher backend

`cosmic-launcher` talks to `pop-launcher` over JSON on pipes. Both are Alpine packages of
the same release; the protocol has no version field, so they must match. One program
serves the service and every plugin by `argv[0]`. The plugins that matter are
`desktop_entries` and `cosmic_toplevel` (window switching); a plugin whose helper program
is not in the image (`qalc`, `fd`) returns nothing.

### The desktop portal

- **Frontend:** the package `xdg-desktop-portal-leandros` (xdg-desktop-portal 1.22.1 from
  `forain/leandros-apk`) and `xdg-permission-store`. It is Alpine's build plus three
  fixes: a crash when a camera stream ends, and two backports that keep the portal from
  hanging when a client leaves the bus while a permission dialog is open. It stays at the
  version of Alpine's own package (`ports/alpine/pins`).
- **Backend:** Alpine's `xdg-desktop-portal-cosmic`, unmodified.
- **Interfaces:** Access, FileChooser, Screenshot, Settings and ScreenCast (through
  PipeWire). gnome-keyring provides the Secret Service; a login does not unlock it.
- **Start order:** the frontend's `.service` runs `/usr/libexec/xdg-desktop-portal-launch`,
  which first starts the backend (`leandros-sysbus activate
  org.freedesktop.impl.portal.desktop.cosmic 100`) and then the frontend. The frontend
  makes one call to the backend at start with a 25 s limit and, when that fails, never
  offers Screenshot; under emulation the backend can need longer. After 100 s the frontend
  starts anyway.
- **Not shipped:** the document portal and the FileTransfer portal. Programs get plain
  `file://` addresses, and the frontend logs one `unknown destination
  org.freedesktop.portal.Documents` warning per login.
- **Screenshot asks once.** The permission is stored per user in the permission store.
  Without a stored grant a headless call waits for the dialog. A screenshot of a screen
  that is switched off gets its answer when the screen is on again.

The portal opens `/proc/<pid>/root` of every caller to look for `.flatpak-info`. Suites:
`portalshot` (a screenshot in a live session) and `portalloop` (a dialog nobody answers
must not stop the portal).

### Other applications

`cosmic-files`, `cosmic-edit`, `cosmic-store`, `cosmic-screenshot`, `cosmic-player`,
`cosmic-monitor` and `cosmic-wallpapers` come from the image lock. The store is described
in [flatpak.md](flatpak.md). The player uses Alpine's GStreamer with the PipeWire plugin of
[`ports/gstreamer`](../../ports/gstreamer). Firefox has a desktop entry and an icon
([../userland/ports.md](../userland/ports.md#firefox)). Settings' Region & language page
needs the `iso-codes` package.

## Design decisions

### Services as the session user, refusing honestly

busd has no set-user-ID helper, so login1 and the others run as the session user. Each
does what an unprivileged process can do and refuses the rest with the error a real
service would give. Powering off, the one operation that needs root, is delegated to init,
which is root and knows which processes belong to a local login. What must run as another
user (fprintd, udisks2) is on the real system bus.

## Limitations & open work

See [limitations.md](limitations.md). In short: no document portal, no sleep states,
`SetLocale` only as root, shutdown inhibitors not enforced.

## Code & tests

| Where | What |
|---|---|
| [artifacts/m6-session-data/start-cosmic-leandros](../../artifacts/m6-session-data/start-cosmic-leandros) | the session launcher |
| [ports/busd/](../../ports/busd/) | busd recipe and patches |
| [ports/dbus/session-pkg/](../../ports/dbus/session-pkg/), [ports/dbus/system-pkg/](../../ports/dbus/system-pkg/) | `dbus-run-session`, `session.conf`, `.service` files; the system bus's policy and services |
| [ports/sysbus/src/](../../ports/sysbus/src/) | the services, their tests and tools |
| [lib/batpolicy](../../lib/batpolicy/batpolicy.rs) | the battery policy (host tests in the file) |
| [ports/portal/](../../ports/portal/), [ports/pipewire/](../../ports/pipewire/), [ports/udev/](../../ports/udev/) | portal, PipeWire and udev configuration |
| [userland/dbusprobe](../../userland/dbusprobe/src/main.rs) | a raw D-Bus client for activation and `ServiceUnknown` |
| [userland/scmtest](../../userland/scmtest/src/main.rs), [userland/spawnwedge](../../userland/spawnwedge/) | socket and thread behaviour the session depends on |

Suites (`runtests.py <arch> <tag> --suite NAME`): `sysbus`, `powerctl`, `cad`, `batlow`,
`portalshot`, `portalloop`, `minimize`, `udisks`, `udevhot`, `seatdesk`, `memguard`; the
compositor-free `svc-test` runs in `regress`.

## See also

- [README.md](README.md), [login.md](login.md), [flatpak.md](flatpak.md), [limitations.md](limitations.md)
- [../audio.md](../audio.md): PipeWire and the sound path
- [../servers/networking.md](../servers/networking.md): AF_UNIX, SCM_RIGHTS
- [../servers/security.md](../servers/security.md): who may power off, mount and change packages
- [../userland/ports.md](../userland/ports.md)
