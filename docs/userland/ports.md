# Ports and packages

Most third-party software in the image is an unmodified package from Alpine edge, pinned
by lock files in [`ports/alpine`](../../ports/alpine/). Software that needs a LeandrOS
patch is a package from our own repository,
[forain/leandros-apk](https://github.com/forain/leandros-apk). `ports/` holds what is
left: recipes for the few things built or repackaged in this tree, configuration, and
notes. This page explains the locks, `apk` on the running system, and the larger ports.

## How ports are built

| Shape | Used for | How |
|---|---|---|
| **Packages from the lock** | COSMIC, Mesa, Firefox, the portal, podman, fonts, tools | unmodified `.apk` files from Alpine edge and forain/leandros-apk, unpacked by the image build; nothing is compiled |
| **Repackaged from Alpine** | PipeWire + WirePlumber, GStreamer's PipeWire plugin, libflatpak | an Alpine container installs locked packages, compiles a few files of our own against them and writes a tree to `ports/<name>/out/<arch>/` that the image build overlays |
| **Cross-built, static musl** | busd, greetd, `leandros-sysbus`, sshd, brush, coreutils | cargo with the pinned nightly for `*-unknown-linux-musl`, `-C relocation-model=static` ([libc.md](libc.md#static-musl)) |
| **Cross-built, dynamic musl** | the libseat and libudev shims, sudo-rs, the installer GUI (and COSMIC with `LEANDROS_COSMIC_FROM_SOURCE=1`) | the toolchain in `scripts/toolchain/dyn` |

Packages were chosen where compiling the upstream stack would have been the whole project
(Gecko, GLib): the same binaries run on Linux, and LeandrOS's job is to be Linux enough
for them. New custom software goes into the package repository, not into a new `ports/`
directory.

A container port is skipped while `out/<arch>/.stamp` is newer than its sources. Without
a working container tool `build-all.sh` uses a tree packaged earlier, and otherwise stops
unless `LEANDROS_SKIP_<NAME>=1`. A container tool must answer within `LEANDROS_CT_TIMEOUT`
(20 s). A failing build step fails `build-all.sh`.

### The lock files

Everything takes the Alpine release from the first line of
[`ports/alpine/toolchain.lock`](../../ports/alpine/toolchain.lock) (`# release edge`). The
locks pin each package by version and sha256, so a commit always builds the same image.

| File in `ports/alpine` | What it is |
|---|---|
| `world`, `world.<arch>` | the packages the image asks for by name (about 100; with dependencies about 370 packages) |
| `<arch>.lock` | every package of the image, pinned; also the hash of the *generated tar* (below) |
| `portworld`, `<arch>.portlock` | what the container ports install |
| `devworld`, `<arch>.devlock` | development packages for the cross sysroots |
| `genworld`, `<arch>.genlock` | the tools that make the generated tar |
| `private.list`, `<arch>.privlock` | single files of packages that are not installed as such (the real `libudev.so.1` in `/usr/lib/eudev`) |
| `toolchain.lock` | build-only packages of the cross toolchain |
| `firmware.list`, `firmware.lock` | linux-firmware files, each with a permanent address (kernel.org, then mirrors); the hash decides |
| `held` | dependencies that `leandros-base` provides in place of Alpine packages |
| `pins` | caps one package at a version |
| `holdback` | `<name> <date> <reason>`: keeps one package at its locked version |
| `keys` | Alpine's signing keys; ours are in [`ports/apk/keys`](../../ports/apk/keys) |

| Command | What it does |
|---|---|
| `scripts/alpine-pins.py follow [--dry-run]` | moves all locks, of both architectures, to what Alpine serves now and prints a table (package, old, new). Any failure puts every lock back |
| `alpine-pins.py status` / `check` | are the pinned versions still served? (from the indexes / by asking for every file) |
| `alpine-pins.py own` | which of our own packages need a library that Alpine no longer has |
| `alpine-pins.py ensure` | what `build-all.sh` runs (below) |
| `scripts/alpine-lock.py refresh <arch>` | resolves `world` again. `--keep [name ...]` leaves every locked package where it is, adds what is new in `world` and moves only the named packages |
| `alpine-lock.py fetch <arch>` | verifies and caches the `.apk` files in `~/.cache/leandros/apk`, makes the generated tar |
| `alpine-lock.py match <arch>` | stops when the COSMIC set mixes versions |
| `alpine-lock.py portlock\|genlock\|private\|generated <arch>` | write the other locks |
| `alpine-lock.py mirror <arch>` | writes a copy of our repository into `LEANDROS_APK_MIRROR` |

**Following Alpine.** Alpine edge deletes a package version as soon as the next one is
published, so a lock stops being fetchable within days. We keep no copies; the locks
follow Alpine. Rules of `follow`:

- Our own packages always match the version of their Alpine counterpart. When Alpine is
  ahead of one, it is kept and reported as "own package behind": the rebuild in
  leandros-apk is due. The same holds for a library that one of our packages still needs.
- A package older than the locked one is refused (a stale mirror), unless `pins` caps it.
- A full move changes libc and every library at once and needs the full test set.

In a build, `ensure` compares the locks with Alpine's indexes. A local build runs `follow`
when a pinned version is gone and says what was upgraded. With `LEANDROS_APK_LOCKED=1`, or
in a FleetCI build, exactly the committed locks are built, so that what was tested is what
is merged; a missing package stops the build. Offline, lock and cache are used with a
warning.

**The LeandrOS package repository.** `leandros` is a third repository beside Alpine's
`main` and `community`: built by GitHub Actions, served from
`https://forain.github.io/leandros-apk/edge/leandros` (the line in the image's
`/etc/apk/repositories`), and signed with the key in `ports/apk/keys`. A package's
signature and hashes are checked before it enters a lock. `LEANDROS_APK_URL` points a
build at another copy, also a `file://` one. It carries:

| Package | Why |
|---|---|
| `cosmic-*-leandros`, metapackage `cosmic-leandros` | COSMIC with GPU rendering and a few patches ([../desktop/README.md](../desktop/README.md#where-cosmic-comes-from)) |
| `mesa-leandros-*` | Mesa ([../graphics/mesa.md](../graphics/mesa.md)) |
| `xdg-desktop-portal-leandros` | the portal with three fixes ([../desktop/session.md](../desktop/session.md#the-desktop-portal)) |
| `linux-pam-leandros` | Linux-PAM with a set-user-ID `unix_chkpwd` |
| `gvfs-leandros` | gvfs without GNOME online accounts and OneDrive |
| `e2fsprogs-leandros` | the patches the installer's ext4 shrink needs |
| `libfprint-validity` | libfprint with the driver of the laptop's fingerprint reader |
| `mame-leandros` | MAME with the LeandrOS OSD ([below](#mame)) |
| `rpi-ffmpeg9-*` (aarch64) | FFmpeg 9.1 with the Raspberry Pi patches (HEVC through V4L2); Alpine's `ffmpeg8-libavcodec` is installed beside it |

**Fetch retries.** Fetches on the host go through
[`scripts/lib/netretry.sh`](../../scripts/lib/netretry.sh): five attempts with 1 to 8 s
between them, on transient failures only (DNS, connect, timeout, HTTP 429 and 5xx). A 404
or a wrong checksum is never tried again.

**Building COSMIC from source** (`LEANDROS_COSMIC_FROM_SOURCE=1`) uses a cache keyed by
content, [`scripts/lib/cosmic-cache.sh`](../../scripts/lib/cosmic-cache.sh): scripts,
patches, sources, toolchain and sysroot make the key; on a hit cargo does not run
(`[cosmic-cache] hit|miss <label> <arch> <key8>`).

### How packages enter the image

[alpinepkgs.py](../../scripts/alpinepkgs.py) and [apkdb.py](../../scripts/apkdb.py)
install the locked packages on the host, without a container. Every file lands in the
image, and `/lib/apk/db` gets one real record per package, so `apk` on the running system
knows them. Package scripts are recorded, not run: what their triggers would produce
(gschemas, MIME database, icon caches) comes from the lock's *generated tar*. Every
machine makes that tar itself, in a container without network, from the locked packages
and tools, so the bytes are the same everywhere; a tar with another hash stops the build.

A generated package, `leandros-base`, owns everything else: the LeandrOS programs and
data, the launchers, the `apk` wrapper and the `/bin` links to tools in `/usr/bin`. It
provides the sonames of its own libraries (libdrm, the libudev and libseat shims, …) and
the names in `ports/alpine/held`, so the dependencies of every package are satisfied; the
image build checks that. `/etc/apk/world` is `leandros-base`, `musl=<version>` and the
names of `world`.

## Live-root apk

`sudo apk add jq htop` and `apk del jq htop` work on the running system. `/usr/sbin/apk`
(also `/bin/apk`) is a wrapper ([apk-wrapper.sh](../../ports/apk/apk-wrapper.sh)) around
`apk.static`: it refuses `leandros-base`, `--purge` and `del musl`. apk needs root. From
the desktop, cosmic-store does the same through the PackageKit facade
([../desktop/flatpak.md](../desktop/flatpak.md#the-packagekit-facade)).

- **File conflicts.** A package that ships a file of the base fails with apk's own
  `trying to overwrite X owned by leandros-base`. `--force-overwrite` is not supported.
- **Package scripts** run under brush; `/bin/busybox.static` and `adduser`, `addgroup`,
  `deluser`, `delgroup` links serve those that call them. openrc services are not started.
- **A new root and added packages.** `pi-sync` and `dev-sync` keep the packages and the
  fingerprint login that the user added: the image records what it shipped
  (`/lib/apk/db/leandros-image`), and only a package the image itself dropped is removed.
- **`apk upgrade`** must not replace our own `-leandros` packages by Alpine's; a test
  checks that it would not.
- Alpine programs run as they are, because the image's libc is Alpine's musl
  ([libc.md](libc.md#alpine-musl-as-the-runtime-libc)).

[scripts/apkroot-smoke.sh](../../scripts/apkroot-smoke.sh) exercises it.

## In-guest builds: apk without containers

The goal is to build LeandrOS inside LeandrOS, where there are no containers for the
build. No port calls podman or docker directly; each runs its Alpine step through
`leandros_alpine_run [--arch A] [--image I] [-e K=V]... [-v HOST:DIR[:ro]]... -- CMD` in
[`scripts/container-lib.sh`](../../scripts/container-lib.sh), which has two backends:

- **container**, on a host: `run --rm --platform ... alpine:<release>`; another
  architecture runs through qemu-user.
- **local**, chosen when `uname -s` is `Leandros` (`LEANDROS_ALPINE_BACKEND=container|local`
  overrides). The first run stages a base root under `$LEANDROS_ALPINE_DIR` (default
  `/var/lib/leandros-alpine/<arch>-base`). Each run copies that root, copies the `-v`
  directories in, runs `CMD` under `chroot`, and copies the writable directories back. It
  needs root, works for the native architecture only (another `--arch` fails with exit
  status 3), does not carry deletions back, and does not mount `/proc`.

[`ports/apk`](../../ports/apk/) ships what the local backend needs:

| Image path | What |
|---|---|
| `/usr/sbin/apk.static` | apk-tools, statically linked |
| `/usr/sbin/alpine-sysroot` | `alpine-sysroot [--arch A] ROOT PKG...`: makes an Alpine root with keys, repositories and `resolv.conf`, then `apk.static --root ROOT add PKG...`. Call it by full path: root's `PATH` is `/bin` |
| `/etc/apk/keys`, `/etc/apk/repositories` | Alpine's keys, and the repositories of the locked release over https |
| `/etc/ssl/certs/ca-certificates.crt`, `/etc/ssl/cert.pem` | Alpine's CA bundle |

The kernel itself builds in such a chroot ([Self-hosting](../development/selfhost.md)).

## Port index

| Port | Contents | Notes |
|---|---|---|
| [alpine](../../ports/alpine/) | the locks ([above](#the-lock-files)) | |
| [apk](../../ports/apk/) | `apk.static`, the wrapper, `alpine-sysroot`, keys, CA bundle; `claude-code-install` | [below](#the-claude-code-cli) |
| [appstream-alpine](../../ports/appstream-alpine/) | the store's catalogue of Alpine packages | [../desktop/flatpak.md](../desktop/flatpak.md) |
| [brush](../../ports/brush/) | the pin and patches for the sibling brush checkout, `sync.sh` | [below](#brush) |
| [busd](../../ports/busd/) | the session D-Bus broker and its patches | [../desktop/session.md](../desktop/session.md#busd) |
| [dbus](../../ports/dbus/) | the session package (`dbus-run-session`, `session.conf`, `.service` files), the system bus's configuration, notes on the reference `dbus-daemon` | [RUNTIME-NOTES.md](../../ports/dbus/RUNTIME-NOTES.md) |
| [sysbus](../../ports/sysbus/), [sysbus-tests](../../ports/sysbus-tests/) | `leandros-sysbus`, `leandros-seat`, `busctl`, the package helper; host tests | [../desktop/session.md](../desktop/session.md#system-services-leandros-sysbus) |
| [greetd](../../ports/greetd/) | upstream greetd with four patches, its configuration, the launchers, `gpu-env` | [../desktop/login.md](../desktop/login.md) |
| [pam-rundir](../../ports/pam-rundir/) | `pam_rundir.so`, the PAM stacks of `sudo` and `su`, `leandros-packages`, `fprint-login` | [../desktop/login.md](../desktop/login.md#real-linux-pam) |
| [sudo-rs](../../ports/sudo-rs/) | `su` and `sudo` (dynamic musl, real Linux-PAM), three patches, `/etc/sudoers`, `/etc/shells` | [../servers/security.md](../servers/security.md#su-and-sudo) |
| [udev](../../ports/udev/) | udev rules, udisks2 mount options, D-Bus service files for udisks2 and gvfs, `udev-env` | [README.md](../../ports/udev/README.md) |
| [input-stack](../../ports/input-stack/) | the **libseat and libudev shims** | [../input.md](../input.md) |
| [mesa](../../ports/mesa/), [gl-stack](../../ports/gl-stack/) | libdrm, libffi and libwayland for the cross sysroot; toolchain wrappers and meson cross files. Mesa itself is the `mesa-leandros` package | [../graphics/mesa.md](../graphics/mesa.md) |
| [gputests](../../ports/gputests/), [nvk-tests](../../ports/nvk-tests/), [vkwl-test](../../ports/vkwl-test/) | GPU test tools: `gpuprobe`, `es31test`, `vkprobe`, `vkquery`, … | [../graphics/README.md](../graphics/README.md) |
| [cosmic-comp](../../ports/cosmic-comp/), [cosmic-idle](../../ports/cosmic-idle/) | the COSMIC patches, and source builds | [../desktop/README.md](../desktop/README.md#few-cosmic-source-patches) |
| [cosmic-greeter](../../ports/cosmic-greeter/), [cosmic-session](../../ports/cosmic-session/), [pop-launcher](../../ports/pop-launcher/) | notes | |
| [cosmic-applets-panel](../../ports/cosmic-applets-panel/) | the panel's `plugins_wings` file | [../desktop/session.md](../desktop/session.md#the-panel-and-its-applets) |
| [cosmic-apps](../../ports/cosmic-apps/), [cosmic-wgpu](../../ports/cosmic-wgpu/), [cosmic-applet-power](../../ports/cosmic-applet-power/), [cosmic-applet-bluetooth](../../ports/cosmic-applet-bluetooth/), [cosmic-applet-network](../../ports/cosmic-applet-network/), [cosmic-wallpapers](../../ports/cosmic-wallpapers/) | source builds for `LEANDROS_COSMIC_FROM_SOURCE=1` (the image uses packages) | |
| [portal](../../ports/portal/) | the portal's configuration and launch script; a source build | [../desktop/session.md](../desktop/session.md#the-desktop-portal) |
| [pipewire](../../ports/pipewire/) | PipeWire + WirePlumber from Alpine, the `leandros-snd-sink` and `leandros-snd-source` nodes, `pipewire-pulse`, a `cosmic.portal` with ScreenCast | [../audio.md](../audio.md) |
| [gstreamer](../../ports/gstreamer/) | Alpine's GStreamer and the patched PipeWire plugin | [below](#gstreamer) |
| [libflatpak](../../ports/libflatpak/) | libflatpak, `flatpak`, bubblewrap from Alpine | [../desktop/flatpak.md](../desktop/flatpak.md#flatpak) |
| [firefox](../../ports/firefox/) | the launcher, preferences, desktop entry | [below](#firefox) |
| [git](../../ports/git/) | `/etc/gitconfig` | |
| [podman](../../ports/podman/) | `storage.conf`, `containers.conf` | [containers.md](containers.md) |
| [kbd-keymaps](../../ports/kbd-keymaps/) | notes and `gen-defkeymap.py` (the kernel's default keymap); the keymaps are Alpine's `kbd-bkeymaps`. `de` is an alias of `de-latin1` | |
| [leandros-installer](../../ports/leandros-installer/) | the installer GUI | [installer.md](installer.md) |
| [openrm](../../ports/openrm/) | NVIDIA's open GPU resource manager, built freestanding for the x86_64 kernel | [../hardware/pc.md](../hardware/pc.md) |

Two shims are the reason COSMIC needs no seatd and no udevd. The **libseat shim** opens
device nodes for one seat, puts the seat's VT into graphics mode and follows VT switches;
in a login with a seat process (`seat=1`) it asks that instead
([../servers/tty-and-vt.md](../servers/tty-and-vt.md)). The **libudev shim** serves the
devices a compositor needs (DRM, input, backlight) without udevd. Both are C shared
objects, because their users bind a C interface.

## Firefox

Firefox runs on both architectures as a Wayland client under COSMIC, with WebRender on
the GPU, HTTP/2 and HTTP/3, FFmpeg media and PipeWire audio. It is Alpine's package with
its dependencies; `ports/firefox/` holds only the launcher, the preferences, the desktop
entry and the icon list.

- **Libraries that Firefox loads with `dlopen`** (FFmpeg, `libpulse`) are named in
  `ports/alpine/world`, because no dependency brings them. Without FFmpeg Firefox falls
  back to a glibc plugin that cannot load; without `libpulse` there is no sound.
- **`/bin/firefox`** ([firefox.sh](../../ports/firefox/firefox.sh)) refuses to start
  without `/dev/dri/renderD128` (exit 78; `LEANDROS_FIREFOX_ALLOW_SOFTWARE=1` overrides,
  for debugging). Otherwise Firefox's own defaults decide WebRender, Wayland, VA-API and
  the process model.
- **Sandboxes are on.** Content, GMP, RDD, socket and utility processes run under seccomp
  in user namespaces and a chroot ([../kernel/namespaces.md](../kernel/namespaces.md#firefoxs-content-sandbox)).
  `LEANDROS_FIREFOX_SANDBOX=0` turns them off. The test is
  `.claude/skills/run-leandros/ffsandbox.py`.
- **Preferences** are installed as `/usr/lib/firefox/defaults/pref/leandros-*.js`.
  [leandros-policy.js](../../ports/firefox/leandros-policy.js) switches updates and
  telemetry off. [leandros-tuning.js](../../ports/firefox/leandros-tuning.js) keeps disk
  writes low, because on a slow USB stick one write can stall the system: no disk cache
  (256 MiB memory cache), session snapshots every 5 minutes, no Safe Browsing downloads,
  no studies, no update checks, no prefetch, and
  `security.remote_settings.intermediates.enabled=false` (otherwise a new profile writes
  and syncs about 1770 certificate files).
- Firefox's JIT keeps W^X: the content process uses Firefox's own write-protect-code
  preference.

## brush

[brush](https://github.com/reubeno/brush) is built from the sibling checkout `../brush`
(`LEANDROS_BRUSH_DIR` overrides). That checkout must be upstream `e46b4ae` plus exactly
the patches in [ports/brush/patches](../../ports/brush/patches/): `sync.sh check` verifies
it, `sync.sh apply` makes it so, and `build_brush` refuses another tree unless
`LEANDROS_BRUSH_UNCHECKED=1`. It also needs the sibling `../crossterm` (0.29.0 with a fix
for cursor-position reports).

| Patch | What it does |
|---|---|
| `0001` | uses the crossterm fork; `kill` builtin (default SIGTERM, `-s N`, `kill -0`) |
| `0002` | a loop yields at every iteration, so background loops cannot freeze the shell |
| `0003` | job control: `fg`, `bg`, `kill %n` signal the whole process group; the terminal is given back on every failure path |
| `0004` | the shell's own stdio is duplicated for a child, so `cmd >&2` and `2>&1` go where they should |
| `0005` | a child changes directory only when the process is not already there (`su leandro -c …` from root's home works) |
| `0006` | `export` assigns `NAME=value` words that come from an expansion (`export $(cat file)`) |
| `0007` (interactive) | a late cursor-position reply no longer ends the shell |
| `0007` (interp) | a compound command in a pipeline runs beside the other parts; a broken pipe ends it with status 141 |
| `0008` | with job control, the shell's own parts of a pipeline (a group, a loop, a function, `read`) are processes of the pipeline's group, so `^Z`, `fg`, `bg` and `^C` work on them |
| `0009` | a list in the background (`( ... ) &`, `a && b &`, a loop with `&`) is a process: it goes on after `exec` and after the script, `$!` is its id, and `wait PID` works |
| `0010` | every background command has its process at once, so `$!` is known as soon as `cmd &` returns |

0008 to 0010 start brush again (`/proc/self/exe --job-part`) and hand it the shell's
state; that costs one start of brush per `&`. All patches have tests in brush's own
suites; the guest-side check is `scripts/shjobs.py`.

Known limits: `( ... )` in the foreground outside a pipeline runs inside the shell; a
background list does not ignore `SIGINT` as bash's does; an EXIT trap set in a background
list is not run; `wait -n`, `-f` and `-p` are missing; `coproc` ends with the shell.

## DOOM

`doom` is [doomgeneric](https://github.com/ozkl/doomgeneric), built from the sibling
`../doomgeneric` against leandros-libc, with the shareware WAD. The LeandrOS platform
sources and Makefile live in [scripts/vendor/doomgeneric](../../scripts/vendor/doomgeneric/)
and are copied over the sibling's; objects and the binary go to the worktree's own
`target/doom/`.

Under COSMIC, DOOM is a Wayland client and plays sound through `pw-cat`. On a text VT it
draws through KMS, or `/dev/fb0` as a fallback. Its music uses a pinned SoundFont.

## MAME

MAME is the package `mame-leandros` (0.285): Alpine's recipe plus the LeandrOS OSD
(`src/osd/leandros/`: a Wayland window or KMS page flips, evdev or `wl_keyboard` input,
gamepads, PipeWire sound) and a few build fixes for musl. Alpine's own MAME does not run
here: it links desktop `libGL.so.1`, which `mesa-leandros` (EGL and GLES only) does not
ship. The package is one static program. ROM sets are zip files in `/`
(`mame -rompath / <game>`); no ROM is in any repository.

## disks-rs, mkfs.fat and mkfs.xfs

AerynOS's [disks-rs](https://github.com/AerynOS/disks-rs) runs unmodified. Its
`disktester` creates a 32 GiB sparse image, attaches a loop device, writes a GPT, syncs
partitions with `BLKPG` and formats them with Alpine's `mkfs.fat` and `mkfs.xfs`. Run it
as `cd /root/disks-rs && disktester`: it loads its scenario relative to the working
directory. The kernel side is in [../servers/filesystems.md](../servers/filesystems.md).

## GStreamer

[ports/gstreamer](../../ports/gstreamer) repackages Alpine's GStreamer like
`ports/pipewire`: `/usr/lib/gstreamer-1.0` (no alsa, pulse, v4l2, soup, gtk or gl
plugins), `gst-launch-1.0`, `gst-inspect-1.0`, `gst-plugin-scanner` and a 30 s test clip
(`clip-mpeg4-vorbis.mkv`).

- **The PipeWire plugin is rebuilt** from vendored sources
  (`ports/gstreamer/data/gst-pipewire-<version>`) with a deadlock fix: upstream holds the
  PipeWire loop lock while it waits for a buffer pool whose activation needs the same
  lock. With the fix `playbin ... audio-sink=pipewiresink`, which cosmic-player uses,
  plays.
- `pipewiresink` has rank NONE: `autoaudiosink` picks it only with
  `GST_PLUGIN_FEATURE_RANK=pipewiresink:PRIMARY`.
- `gst-launch-1.0` needs `/usr/bin` on `PATH`.

## The Claude Code CLI

The Claude Code CLI runs unmodified on both architectures, for any user: on a text VT,
in tmux and in cosmic-term. Its npm package holds one native program of about 250 MB,
linked against musl, so there is nothing to build and no node.

```sh
/usr/sbin/claude-code-install   # once, as root
claude --version                # any user
claude                          # ~/.claude lives in the caller's real home
alpine-run tmux                 # any other command of the Alpine root, as the caller
```

- **[claude-code-install](../../ports/apk/claude-code-install.sh)** makes the Alpine root
  `/opt/alpine` with `alpine-sysroot` (bash, curl, ca-certificates, ripgrep, git),
  downloads the musl package from `registry.npmjs.org` into a private directory, checks
  it against the sha512 that npm publishes, and unpacks the program to
  `/opt/alpine/opt/claude-code/<version>/claude`. `CLAUDE_CODE_VERSION` and
  `CLAUDE_CODE_SHA512` pin a release; the default is the latest. A later run keeps the
  program only when its recorded hash still matches.
- **`/bin/claude`** ([userland/claude-run](../../userland/claude-run/src/main.rs)) is
  set-user-ID root, because `mount` and `chroot` need privilege and the program must run
  inside the root (it reads its code from `/proc/self/exe` and needs Alpine's bash,
  ripgrep and git). `/bin/alpine-run` is a hard link that runs any command. It
  1. refuses unless `/opt/alpine` and its `etc` belong to root and nobody else can write
     them;
  2. mounts `proc`, `/dev`, `/tmp` and `/home` into the root (and the caller's home when
     it is elsewhere);
  3. adds the caller's `passwd` line and groups to the root's files;
  4. chroots, drops to the caller's groups and ids, and checks that `setuid(0)` fails;
  5. runs the program in the caller's working directory with the caller's environment
     without `LD_*`.
- **No credential is in the image.** `scripts/claudecode-smoke.sh <arch>` boots,
  installs, runs `claude --version`, drives the first screens through tmux, and checks
  the network with a made-up key, expecting the server's `401`.

## See also

- [README.md](README.md), [libc.md](libc.md), [programs.md](programs.md)
- [../desktop/README.md](../desktop/README.md): how the COSMIC packages fit together
- [../graphics/mesa.md](../graphics/mesa.md): Mesa drivers and patches
- [../getting-started/building.md](../getting-started/building.md): sibling repositories and build options
