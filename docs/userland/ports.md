# Ports

`ports/` holds the build recipes for third-party software, each with the exact toolchain
invocation that produces a working binary for LeandrOS, and the notes that explain every
deviation from upstream. This page indexes every port, summarises the design choices each
one records, and covers the larger applications — Firefox, brush, DOOM, MAME and disks-rs —
some of which are built from sibling checkouts rather than from `ports/`.

## How ports are built

Three shapes recur, and each port's recipe says which it uses:

| Shape | Used for | How |
|---|---|---|
| **Cross-built from source, static musl** | busd, greetd, `leandros-sysbus`, brush, coreutils | `cargo +nightly` for `*-unknown-linux-musl`, `-C relocation-model=static`, Rust's or Alpine's musl ([libc.md](libc.md#static-musl)); each port's `build.sh` owns its toolchain details |
| **Cross-built from source, dynamic musl** | COSMIC, Mesa, the libseat/libudev shims, pop-launcher, xdg-desktop-portal-cosmic | the shared toolchain in the artifacts tree (`build-rust.sh`, `gen-cargo-config.sh`, merged sysroots); meson cross files for C libraries |
| **Repackaged from Alpine (edge)** | Firefox, PipeWire + WirePlumber, the xdg-desktop-portal frontend | `apk add` inside Alpine of the lock's release (edge) for the target architecture (a podman/docker container on the host, a chroot staged with `apk.static` inside LeandrOS — see [In-guest builds](#in-guest-builds-apk-without-containers)), collect the `DT_NEEDED` closure, keep the ELFs as Alpine built them (no soname rewrite or SSP shim for PipeWire, GStreamer, the portal and the GPU Mesa stage; Firefox and git still rewrite), write a rootfs-shaped tree to `ports/<name>/out/<arch>/` that mkfs overlays |

Repackaging was chosen where compiling the upstream C/C++ stack would have been the whole
project (Gecko, GLib): the same binaries run on Linux, and LeandrOS's job is to be Linux enough
for them. Container ports are stamp-skipped while `out/<arch>/.stamp` is newer than the port
sources; without a working container tool, `build-all.sh` reuses a previously packaged tree
and otherwise stops loudly unless `LEANDROS_SKIP_<NAME>=1` — an image silently missing its
audio stack or portal is worse than a clear error. A container tool must *answer* within
`LEANDROS_CT_TIMEOUT` (20 s), so a hung daemon is a fast failure, not a build that waits
forever.

**Which Alpine.** Every port and the image itself take the Alpine release from one place: the first line of [`ports/alpine/toolchain.lock`](../../ports/alpine/toolchain.lock) (`# release edge` or `vX.Y`), read by [`scripts/lib/alpine-release.sh`](../../scripts/lib/alpine-release.sh) and sourced through `container-lib.sh` (`ALPINE_REL`, `ALPINE_IMAGE`, `ALPINE_REPO_BASE`). No script hard-codes a release. The image tracks **Alpine edge** (rolling): `scripts/alpine-lock.py refresh` re-resolves the lock, and the per-arch lock files pin exactly what was resolved (versions and sha256), so a build is reproducible until the next refresh. The edge lock carries musl 1.2.6, Firefox 161, podman 6.1, netavark 2.1, crun 1.31, bubblewrap 0.13 and PipeWire 1.6 at the time of writing. A refresh needs the full test set, because it moves libc and every library at once.

**Following Alpine.** Alpine edge deletes a package version as soon as the next one is published, so a lock stops being fetchable from Alpine within days. We do not keep copies of Alpine's files: the locks follow Alpine. The sha256 in the lock still decides every file (cache, then the package repository; a file with another hash is never used), and when neither has a pinned version the build stops and says to run `follow`. [`scripts/alpine-pins.py`](../../scripts/alpine-pins.py) `follow` moves ALL locks (both architectures, the dev, generator and port locks, the toolchain lock and the firmware lock) to what Alpine serves now, with the resolver of [`alpine-lock.py`](../../scripts/alpine-lock.py), both architectures from the same index state, and prints a table (package, old, new); a package with the same version and hash leaves its file alone. Our own packages from forain/leandros-apk always match the version of their vanilla counterpart: when Alpine is already ahead of one, the package is kept and reported as "own package behind" (the leandros-apk rebuild is due), a vanilla package is never mixed in. The same holds for a library: when one of our packages still needs a soname Alpine has moved on from, the locked package that provides it stays, with what depends on it. A package older than the locked one is refused (a stale mirror), unless `ports/alpine/pins` caps it, and any failure puts every lock file back. `ports/alpine/holdback` (`<name> <YYYY-MM-DD> <reason>`) keeps one package at its locked version; every `follow` report lists it until the line is removed. In a build, `alpine-pins.py ensure` (run by `build-all.sh`) compares the locks with Alpine's APKINDEX files (a few requests): a normal local build runs `follow` when a pinned version is gone, says which packages were upgraded and builds with them; `LEANDROS_APK_LOCKED=1` or a FleetCI build (`FLEET_SHA` set) builds exactly the committed locks, so that what was tested is what is merged, the cache may serve a vanished version and a missing one stops the build; offline, the lock and the cache are used with a warning. `alpine-pins.py check` lists every pin Alpine no longer serves. linux-firmware is the exception for the files: `firmware.lock` pins each file with a permanent URL (the linux-firmware tag at kernel.org, the RPi-Distro commits Alpine builds from), used when Alpine no longer serves the package at the locked version. When git.kernel.org refuses a machine (403), the file comes from the GitLab mirror of the same tree, and at last from the release archive on cdn.kernel.org; the hash in the lock decides about every one of them.

**What the container ports install.** `ports/pipewire`, `ports/gstreamer` and `ports/libflatpak` take prebuilt Alpine packages and compile a few files of our own against them. [`ports/alpine/portworld`](../../ports/alpine/portworld) names those packages per port, `ports/alpine/<arch>.portlock` pins them with all dependencies (`alpine-lock.py portlock <arch>`, or `alpine-pins.py follow`), a package the image has too at the image's version. `build.sh` puts the locked files into the container, which installs exactly these and has no network, so every machine stages the same tree from one commit; a port's lines in the lock are part of its source hash, so a changed version stages it again.

**Our own packages.** `scripts/alpine-pins.py own` compares every package of the `leandros` repository with Alpine's current
indexes and lists each library or package it needs that Alpine no longer has: that package has to be rebuilt in
`forain/leandros-apk`. A build that asks Alpine prints the same lines as warnings.

**The LeandrOS APK repository.** Packages that need LeandrOS-specific patches are not ports in this tree: they ship as APKs from a public, signed Alpine repository, [forain/leandros-apk](https://github.com/forain/leandros-apk), built by GitHub Actions and served from GitHub Pages (`https://forain.github.io/leandros-apk/edge/leandros`, the line written to the image's `/etc/apk/repositories`). `leandros` is a third repository beside `main` and `community` in [`alpine-lock.py`](../../scripts/alpine-lock.py): its index signature is verified against the key in [`ports/apk/keys`](../../ports/apk/keys) (`LEANDROS_APK_KEY` names another), Alpine's own indexes against Alpine's keys in [`ports/alpine/keys`](../../ports/alpine/keys/README.md). The signed index vouches for a package's control part and that for its data part (`datahash`); both are checked before a package enters a lock, and the lock's sha256 is the pin afterwards. `LEANDROS_APK_URL` points a build at another copy, including a `file://` mirror for offline builds or packages from a pull request (`alpine-lock.py mirror <arch>` writes one into `LEANDROS_APK_MIRROR`). Today it carries `e2fsprogs-leandros` (the undo-durable and shrink-guard patches the installer's ext4 shrink needs), the patched `xdg-desktop-portal-leandros` (taken by the [portal](../../ports/portal/) port build), and on aarch64 `rpi-ffmpeg9-*`, FFmpeg 9.1 with the Raspberry Pi patch set (V4L2 request HEVC hwaccel, `hevc_v4l2m2m`, SAND frames), which replaces the `ffmpeg-lib*` names. Alpine's `ffmpeg8-libavcodec` (`libavcodec.so.62`) is installed beside it on both arches for software that still links the older libavcodec; x86_64 uses stock Alpine FFmpeg. New custom userland goes into that repository, not into a new `ports/` directory.

**Fetch retries.** Host-side fetches (curl, wget and git in `build-all.sh`, the port fetchers, `alpine-lock.py`, the soundfont) go through [`scripts/lib/netretry.sh`](../../scripts/lib/netretry.sh) and `netretry.py`: five attempts with 1 to 8 s backoff, on transient failures only (DNS, connect, timeout, HTTP 429 and 5xx), because the build hosts' resolver occasionally drops replies under load. A 404 or a checksum failure is never retried. Inside the Alpine build containers `apk`, `pip` and `wget` retry the same way (`net_apk`, `net_pip`, `net_shim`; an unsatisfiable dependency fails at once).

**`build-all.sh` exit status.** A failing build step now fails the script (`phase()` no longer runs its step in a context that swallows the exit status), so a half-built image cannot pass as a build.

**COSMIC binary cache.** The COSMIC cargo builds (cosmic-apps, the applets, the panel applets, the installer, cosmic-comp, cosmic-idle) sit behind a content-keyed cache, [`scripts/lib/cosmic-cache.sh`](../../scripts/lib/cosmic-cache.sh). The key is a hash of the scripts and patches, the source tree contents (and git HEAD and status), the generated cargo config, the toolchain wrappers, rustc and cargo versions, the build environment and the contents of the sysroot it links. On a hit the cached binaries are staged into the tree's `target/m6-out` ([`scripts/lib/m6out.sh`](../../scripts/lib/m6out.sh); `LEANDROS_M6_OUT` overrides, the old shared directory is only a per-file fallback baseline) and cargo does not run; on a miss the build runs and the binaries are stored by key (`[cosmic-cache] hit|miss <label> <arch> <key8>` is logged; `flock` serialises two trees that miss at once; the newest 6 keys per binary are kept). Two things keep the cargo target directories shared between trees: the apps link a content-named, shared `ssp_guard` object instead of a per-tree path (the per-tree rustflag used to re-hash about 640 crates in every tree, about 18 GB per hour of cache growth), and `cosmic-apps` builds one cargo target directory per libcosmic revision, grouping apps whose `Cargo.lock` pins the same one.

### In-guest builds: apk without containers

The long-term goal is building LeandrOS inside LeandrOS, and there are no containers in the
guest. No port calls podman/docker directly; each runs its Alpine step through
`leandros_alpine_run [--arch A] [--image I] [-e K=V]... [-v HOST:DIR[:ro]]... -- CMD`
in [`scripts/container-lib.sh`](../../scripts/container-lib.sh). That helper has two backends:

- **container**, on the host: the same `run --rm --platform ... alpine:<release>` command line as
  before. Cross-arch runs use binfmt/qemu-user.
- **local**, chosen automatically when `uname -s` is `Leandros` (or `/etc/os-release` has
  `ID=leandros`). `LEANDROS_ALPINE_BACKEND=container|local` overrides the choice. The first
  run stages a base root matching the `alpine:<release>` image under `$LEANDROS_ALPINE_DIR`
  (default `/var/lib/leandros-alpine/<arch>-base`). Each run then copies that root, copies
  the `-v` directories into it, and runs `CMD` under `chroot` with a clean environment.
  Afterwards it copies the writable mounts back. The helper predates bind mounts (the
  kernel now has `mount --bind` and `mount -t proc|devtmpfs|sysfs` into a chroot), so
  copying is still how its `-v` mounts work. Deletions made inside a run are not propagated back. Only the
  native architecture works, because the guest has no qemu-user. A foreign `--arch` fails
  with a clear message. The local backend needs root, because `chroot(2)` requires euid 0.

Inside the chroot, everything is Alpine's own userland, including Alpine's musl as
`/lib/ld-musl-<arch>.so.1`. The scripts written for the container therefore run there
unchanged. They need neither the soname rewrite nor the `__stack_chk_guard` shim.

[`ports/apk`](../../ports/apk/) ships what the local backend needs. `build.sh` fetches the
files from `dl-cdn.alpinelinux.org` on the host and keeps them in `~/.cache/leandros/apk`.
apk-tools-static and alpine-keys are pinned by version and sha256. It runs as a
`build-all.sh` step and needs no container. mkfs overlays the results:

| Image path | What |
|---|---|
| `/usr/sbin/apk.static` | apk-tools 2.14.6, statically linked: it runs on LeandrOS as-is |
| `/usr/sbin/alpine-sysroot` | `alpine-sysroot [--arch A] ROOT PKG...`: seeds `ROOT/etc/apk` with the keys, repositories and `resolv.conf`, then runs `apk.static --root ROOT [--initdb] --arch <native> add PKG...` |
| `/etc/apk/keys`, `/etc/apk/repositories` | the Alpine release keys, and the locked release's main + community over https |
| `/etc/ssl/certs/ca-certificates.crt`, `/etc/ssl/cert.pem` | Alpine's CA bundle. The image had no CA store before; Firefox uses NSS's own |

### Live-root apk

`sudo apk add jq htop` and `apk del jq htop` work on the running root. `/usr/sbin/apk` (also
`/bin/apk`) is a `#!/bin/sh` wrapper from [apk-wrapper.sh](../../ports/apk/apk-wrapper.sh): it
refuses `leandros-base`, `--purge` and `del musl` as arguments (`add musl-dev`, `upgrade` and `fix` work), creates `/lib/apk/exec` and the
cache directories, and execs `apk.static`. apk runs install scripts in a chroot, so it needs
root (`sudo`).

mkfs stages the vanilla Alpine packages named in [ports/alpine/world](../../ports/alpine/world)
(firefox, git, ripgrep, dosfstools, xfsprogs, dbus-libs, iso-codes, kbd-bkeymaps, apk-tools-static,
busybox-static, musl, ca-certificates-bundle, alpine-keys, fonts, ffmpeg, ...; ~150 packages) from the
lock `ports/alpine/<arch>.lock` ([alpine-lock.py](../../scripts/alpine-lock.py) `refresh` writes it,
`fetch` verifies and caches the `.apk` files in `~/.cache/leandros/apk`; the lock records the Alpine
release, no release is hard-coded). [alpinepkgs.py](../../scripts/alpinepkgs.py) + [apkdb.py](../../scripts/apkdb.py)
install them host-side with no container: every file lands in the image, and
`/lib/apk/db/{installed,triggers,scripts.tar.gz}` get one real record per package (checked against apk's
own records by `alpinepkgs.py crosscheck`). Maintainer scripts are recorded, not run: trigger outputs
(gschemas, mime db, icon caches, fonts.dir) come from the lock's *generated tar*, owned by leandros-base. Every machine makes it itself when its cache does not have it (`alpine-lock.py fetch`, which `build-all.sh` runs, needs podman or docker for that): a container without network installs the locked packages with the tools pinned in `ports/alpine/<arch>.genlock` (named in `genworld`, moved by `alpine-pins.py follow`), so the bytes are the same everywhere, and a tar with another hash than the lock's stops the build. A single file of a package that is not installed as such is named in `ports/alpine/private.list` and pinned in `<arch>.privlock` (today the real `libudev.so.1` in `/usr/lib/eudev`, beside the shim in `/usr/lib`).
`/etc/apk/world` is `leandros-base`, `musl=<ver>` and the lock's world names.

`leandros-base` owns the rest: the LeandrOS binaries and data, `/bin/firefox` (the launcher; a
`firefox.desktop` in `/usr/local/share/applications` shadows Alpine's), `/etc/gitconfig`, the
apk wrapper and shims (`/usr/sbin/{apk,adduser,...}` exec `/sbin/apk.static` and `/bin/busybox.static`),
and compat symlinks `/bin/{git,less,nano,rg}` -> `/usr/bin`, `/bin/mkfs.{fat,xfs}` -> `/sbin`.
It does not own `/lib/apk`, `/etc/apk/{world,arch}`, `passwd`/`group`/`shadow`/`resolv.conf` or the
`home root tmp var run proc sys dev mnt media` trees. A LeandrOS ship-set file at a path a package owns
is dropped by mkfs (`apk-shadow: N dropped (M differ)`; a differing GPU/pipewire/gstreamer library is fatal).
It provides:

- `so:<soname>=<ver>` for every ELF of its own in `/lib` and `/usr/lib` (libdrm, libpixman, libxkbcommon,
  libudev, libseat, the Mesa stage); `ports/alpine/held` lists the dependencies it satisfies instead of
  the Alpine packages (`mesa-egl`, `mesa-gl`, ... are provided as `<name>=0-r99`);
- `/bin/sh`, `alpine-baselayout*`;
- one `<pkg>=<ver>` for each remaining ports' `CLOSURE.txt` (pipewire, gstreamer, portal) that is not
  itself a lock package.

mkfs checks that every dependency of every record is satisfied.

Conflict policy: a package that ships a base file fails with apk's own `trying to overwrite X
owned by leandros-base`. `--force-overwrite` bypasses it and is unsupported. See [libc.md](libc.md#alpine-musl-as-the-runtime-libc) for the libc layout
. Install scripts run under brush; `/bin/busybox.static` plus `adduser`, `addgroup`,
`deluser` and `delgroup` shims serve the packages that call them. Triggers, openrc and
services are out of scope.

Limits: `apk upgrade` is unsupported (a newer repository library could be picked over a base
provide and then hit the file conflict). An image refresh (pi_sync, the installer reinstall,
deploy) rewrites `installed` and `world`: files of user-installed packages stay on disk but the
database forgets them. [scripts/apkroot-smoke.sh](../../scripts/apkroot-smoke.sh) drives it.

Running Alpine binaries *outside* a chroot, against the guest's libc, is a separate matter:

- `DT_NEEDED libc.musl-<arch>.so.1` needs neither a rewrite nor a symlink for the dynamic
  linker. musl's `load_library` treats any `libc.*` name as itself (the reserved-name check
  in `ldso/dynlink.c`), and the guest's interpreter is that same musl.
- (Obsolete: the guest `libc.so` exports exactly the then-current Alpine musl's dynamic symbols, including
  `__stack_chk_guard`; no preload is needed.) The old obstacle was aarch64's `__stack_chk_guard`, which the guest `libc.so` does not
  export. This was the (since retired) zig-built libc's ld.lld visibility problem recorded in the musl-dynamic notes.
  Until libc exports it, use `LD_PRELOAD=/usr/lib/libleandros_ssp.so.1` for such binaries.
  The repackaged ports keep their `patchelf` rewrite, which is still the right tool for
  shipping into the image.
- This was verified in-guest on 2026-10-12. Alpine's `make` run from an unjailed root works
  on x86_64. On aarch64 it fails with `__stack_chk_guard: symbol not found`, and works with
  the preload.

Verified on 2026-10-12 on both architectures, aarch64 under HVF and x86_64 under TCG on the
Mac:

- `/usr/sbin/alpine-sysroot` staged a base root over https. That covered DNS, TLS through
  the shipped CA bundle, and key verification.
- Package scripts and triggers ran inside the root.
- `leandros_alpine_run` then ran `apk add gcc musl-dev make`, `gcc` and the built binary
  inside the chroot, and copied `/out` back. That took about 40 s on aarch64.
- A foreign `--arch` fails with exit status 3.
- The kernel itself builds in such a chroot with the pinned nightly (2026-10-13). See
  [Self-hosting](../development/selfhost.md).

Making this work needed four kernel fixes in the same lane:

- `PT_INTERP` resolved inside the chroot.
- Shebang script paths made jail-relative.
- `fchdir` kept inside the jail.
- aarch64 `open(2)` flags translated, because `O_LARGEFILE` read as `O_NOFOLLOW`.

It also needed one f2fs fix: `rename` keeps `DT_LNK`.

Known gaps:

- **`/proc` inside a chroot.** It does not appear, and `mount -t proc` onto the root fails.
  Busybox `readlink /proc/self/exe` fails there.
- **Path length.** Paths are limited to 255 bytes, and that limit includes the jail
  prefix, so keep `LEANDROS_ALPINE_DIR` short.
- **f2fs symlinks to tmpfs.** An f2fs symlink whose target is on tmpfs (`/tmp`) does not
  resolve.
- **`/usr/sbin` on `PATH`.** The root shell's `PATH` is only `/bin`, so call
  `/usr/sbin/alpine-sysroot` by full path.
- **Copy cost.** Each run copies the base root (about 7 MiB) and every `-v` directory.

## Port index

| Port | Contents | Notes |
|---|---|---|
| [mesa](../../ports/mesa/) | libdrm, libffi and libwayland for the cross sysroot, and the stack-protector guard; Mesa itself is the package `mesa-leandros` | [README.md](../../ports/mesa/README.md), [../graphics/mesa.md](../graphics/mesa.md) |
| [gl-stack](../../ports/gl-stack/) | GL support libraries, the shared cross toolchain wrappers and meson cross files, and test clients (`kmscube`); the history of the first dynamic binaries | [NOTES.md](../../ports/gl-stack/NOTES.md) |
| [input-stack](../../ports/input-stack/) | the **libseat / libudev shims** (libinput, libevdev, mtdev, libxkbcommon, pixman, libdisplay-info, xkeyboard-config are Alpine packages: `ports/alpine/world`, -dev halves via `scripts/alpine-dev.py`) | [NOTES.md](../../ports/input-stack/NOTES.md), [../input.md](../input.md) |
| [busd](../../ports/busd/) | the session D-Bus broker actually used, and its five patches | [README.md](../../ports/busd/README.md), [../desktop/session.md](../desktop/session.md#busd) |
| [dbus](../../ports/dbus/) | the reference `dbus-daemon` runtime notes, a zbus test client, and the **session package**: `dbus-run-session`, `session.conf`, the `.service` files | [RUNTIME-NOTES.md](../../ports/dbus/RUNTIME-NOTES.md) |
| [sysbus](../../ports/sysbus/) | `leandros-sysbus`: login1, locale1, UPower, power-profiles, PolicyKit1, RealtimeKit1, and the `probe` client | [README.md](../../ports/sysbus/README.md) |
| [greetd](../../ports/greetd/) | upstream greetd, its config, its launchers, linked against Alpine's real Linux-PAM (stack in `/etc/pam.d/greetd`) | [README.md](../../ports/greetd/README.md), [../desktop/login.md](../desktop/login.md) |
| [cosmic-greeter](../../ports/cosmic-greeter/) | greeter build configuration (`--no-default-features`), and why there is no patch | [README.md](../../ports/cosmic-greeter/README.md) |
| [cosmic-session](../../ports/cosmic-session/) | session build recipe, and the retired `env_rx` patch with its retirement measurement | [README.md](../../ports/cosmic-session/README.md) |
| [cosmic-comp](../../ports/cosmic-comp/) | the one approved COSMIC patch (closed-window texture leak) and its build | [README.md](../../ports/cosmic-comp/README.md) |
| [cosmic-wgpu](../../ports/cosmic-wgpu/) | rebuilds the libcosmic clients with iced's wgpu renderer, by feature flags only | [build-wgpu-clients.sh](../../ports/cosmic-wgpu/build-wgpu-clients.sh) |
| [pop-launcher](../../ports/pop-launcher/) | the launcher's search backend, unmodified | [README.md](../../ports/pop-launcher/README.md) |
| [cosmic-applets-panel](../../ports/cosmic-applets-panel/) | the upstream panel applets (time, battery, notifications, status-area, workspaces, input-sources, a11y, app-list) with their `.desktop` files, staged together or not at all | [build.sh](../../ports/cosmic-applets-panel/build.sh), [../desktop/session.md](../desktop/session.md#the-panel-and-its-applets) |
| [cosmic-applet-power](../../ports/cosmic-applet-power/), [cosmic-applet-bluetooth](../../ports/cosmic-applet-bluetooth/) | the power and Bluetooth applets; the latter links `libdbus-1.so.3` from Alpine's dbus-libs (client library only, sha256-pinned) | [../desktop/session.md](../desktop/session.md#the-panel-and-its-applets) |
| [cosmic-apps](../../ports/cosmic-apps/) | cosmic-files, cosmic-edit and cosmic-screenshot (epoch-1.3.0, no gvfs or io-uring) with icons | [../desktop/session.md](../desktop/session.md#the-panel-and-its-applets) |
| ripgrep (vanilla Alpine package, [lock](../../ports/alpine/)) | `rg`, behind the `grep` shim | [programs.md](programs.md) |
| [portal](../../ports/portal/) | xdg-desktop-portal frontend (Alpine) + xdg-desktop-portal-cosmic (cross-built, unmodified) | [build.sh](../../ports/portal/build.sh), [../desktop/session.md](../desktop/session.md#the-desktop-portal) |
| [apk](../../ports/apk/) | `apk.static`, `alpine-sysroot`, Alpine keys/repositories and a CA bundle for in-guest builds; `claude-code-install` and its `claude` launcher | [build.sh](../../ports/apk/build.sh), [In-guest builds](#in-guest-builds-apk-without-containers), [below](#the-claude-code-cli) |
| git (vanilla Alpine package, [lock](../../ports/alpine/)) | git + git-remote-https, less, nano, OpenSSH's `sftp-server` and `/etc/terminfo`, symlinks in the staged tree become hard links in the image | [programs.md](programs.md#sshd) |
| [pipewire](../../ports/pipewire/) | PipeWire + WirePlumber from Alpine (version per the lock; 1.6 at the time of writing), the `leandros-snd-sink` virtio-snd sink, `pipewire-pulse`, `cosmic-applet-audio`, a ScreenCast-enabled `cosmic.portal` | [build.sh](../../ports/pipewire/build.sh), [../audio.md](../audio.md) |
| [gstreamer](../../ports/gstreamer/) | GStreamer 1.24.11 (core, plugins-base/good whitelist, gst-libav on FFmpeg 6.1) and the PipeWire plugin from Alpine (1.2.7 when this row was written; 1.6 on the edge lock), `gst-launch-1.0`/`gst-inspect-1.0`, a 30 s test clip, and the `-dev` files merged into the cross sysroot for cosmic-player's gstreamer-rs crates | this file |
| iso-codes (vanilla Alpine package, [lock](../../ports/alpine/)) | Debian iso-codes 4.18.0 JSON tables (sha256-pinned) for Settings' Region page | [world](../../ports/alpine/world) |
| kbd-bkeymaps (Alpine) + [kbd-keymaps](../../ports/kbd-keymaps/) | `/usr/share/bkeymaps/<dir>/<name>.bmap.gz` for `loadkmap` (aliases for kbd names such as `de-latin1`, `uk`); the README and `gen-defkeymap.py` (kernel default map) stay |
| firefox (vanilla Alpine package, [lock](../../ports/alpine/)) | Alpine's prebuilt Firefox, its closure, FFmpeg and libpulse, the launcher and prefs | [below](#firefox) |
| [sudo-rs](../../ports/sudo-rs/) | `su` and `sudo` (sudo-rs v0.2.15, dynamic musl, real Linux-PAM), five patches, `/etc/sudoers` and `/etc/shells` | [README.md](../../ports/sudo-rs/README.md), [../servers/security.md](../servers/security.md#su-and-sudo) |
| [brush](../../ports/brush/) | the pin and patches for the sibling brush checkout, and `sync.sh` | [README.md](../../ports/brush/README.md), [below](#brush) |
| dosfstools, xfsprogs (vanilla Alpine packages, [lock](../../ports/alpine/)) | `mkfs.fat`, `mkfs.xfs` for disks-rs, found by bare name via /bin symlinks |
| [openrm](../../ports/openrm/) | NVIDIA's open GPU resource manager built freestanding for the x86_64 kernel (feature `nvidia`) | [../hardware/pc.md](../hardware/pc.md) |

## Design notes by port

### The graphics and input foundation

- **gl-stack** records how the first dynamic binaries came to exist: a merged sysroot per
  architecture (musl `libc.so` + `ld-musl`, libdrm, Mesa, libwayland, libffi, the input
  libraries), clang as the C compiler with ld.lld as the linker, and an acceptance check
  that every output is `ET_DYN` with `PT_INTERP=/lib/ld-musl-<arch>.so.1` and zero host
  libraries in its `DT_NEEDED` closure. `kmscube`, smithay's `anvil` and a first cosmic-comp
  link were the rungs. cosmic-comp's smithay feature set is hard-wired in its
  `[dependencies]`, not gated by its own features, so `--no-default-features` drops only
  systemd/logind.
- **input-stack**'s two shims are the reason COSMIC needs no seatd or udev daemon. The
  **libseat shim** implements the `libseat-sys` imports over plain `open`/`close` of device
  nodes for a single `seat0`, puts the seat's VT into `KD_GRAPHICS`, and follows VT switches;
  the **libudev shim** serves a small, data-driven static device model of the QEMU device set
  (`card0`, `renderD128`, the evdev nodes) in place of udevd and netlink uevents. Both are C
  shared objects, because their consumers bind a C ABI, and need only `libc.so`. Their limits — no seatd broker, so the
  greeter's compositor must stay root — are recorded in
  [../desktop/limitations.md](../desktop/limitations.md#login-and-privilege).
- **mesa**: Mesa comes from the packages `mesa-leandros-*` of the LeandrOS APK repository
  ([source](https://github.com/forain/leandros-apk/tree/main/leandros/mesa-leandros)). Its patch `0001` makes EGL report a missing
  robust-access extension as `EGL_BAD_ATTRIBUTE`, so wgpu-hal retries without robustness on
  hosts like ANGLE/Metal; patch `0002` stops virgl emitting triangle fans on GLES hosts,
  because ANGLE-on-MoltenVK draws only the first triangle of a fan (which painted magenta
  over Firefox and settings windows on the Mac). `ports/mesa` keeps small builds for the cross
  sysroot; all four patches are listed in [../graphics/mesa.md](../graphics/mesa.md#patches).

### The desktop

- **cosmic-greeter / cosmic-session / cosmic-comp** document the zero-patch policy in
  practice: the greeter's patch replaced by a staging decision, the session's patch retired
  after two kernel fixes with a before/after measurement, and the single approved compositor
  patch with its upstream references and a "remove when upstream merges" note
  ([../desktop/README.md](../desktop/README.md#almost-no-cosmic-source-patches)).
- **cosmic-wgpu** turns on libcosmic's `wgpu` feature for the greeter, launcher,
  notifications, OSD, workspaces and files applet (Settings, App Library and the terminal
  already had it). wgpu's Vulkan and GLES backends are `dlopen`ed, so no `DT_NEEDED` changes;
  `/bin/gpu-env` decides the backend at run time. Panel applets stay on tiny-skia for the
  reason in [../desktop/session.md](../desktop/session.md#the-panel-and-its-applets).
- **busd** carries the `ServiceUnknown`, activation and unique-activation patches. Its README
  still holds an early investigation ("W1 tokio wedge") whose conclusion was later overturned
  ([../desktop/session.md](../desktop/session.md#the-historical-busd-wedge)); and a changed
  patch needs `rm -rf ports/busd/.work`, because patches are applied only on first extract.
- **dbus**: the reference `dbus-daemon` and a static zbus client were runtime-verified in
  Alpine containers on both architectures before anything was booted, which is how busd's
  routing was known to work on Linux when LeandrOS-side symptoms appeared.
- **greetd**: three patches (`/proc/self/exe` re-exec, fakegreet's `canonicalize`, the
  socket directory), a dynamic link against Alpine's real `libpam.so.0`, and a Landmines section worth reading before touching the login path
  ([../desktop/login.md](../desktop/login.md)).
- **pop-launcher**: built at exactly the revision `cosmic-launcher` pins, because the JSON
  wire protocol has no version field; plugins as hardlinks to the multicall binary.
- **portal** and **pipewire** are both Alpine repackages plus one cross-built or compiled
  LeandrOS piece (the COSMIC backend; the virtio-snd sink). The real `libpipewire-0.3.so.0`
  replaces an inert stub that cosmic-settings-daemon and the portal backend were originally
  linked against (same ABI, no rebuild). PipeWire's sink is the graph driver, timed like
  spa-alsa's timer-based scheduling against a `GET_DELAY` ioctl, rather than a blocking writer
  that would have kept the kernel spool full and spun a CPU.
- **sysbus** is one binary with one subcommand per service, so busd's `.service` files are
  the whole configuration; mkfs refuses an image whose `.service` `Exec=` is missing or stale.

**The portal build cache.** `ports/portal/build-backend.sh` used to put worktree paths (`out/stub-<arch>`, `out/sdk-<arch>`) into cargo's rustflags, which are part of a unit's hash; with one shared `CARGO_TARGET_DIR` every lane worktree produced a complete second set of hashes, and the cache grew to 236 GB. The SDK and stub directories are now reached through symlinks under `$CACHE/portal-stable/<arch>/`, refreshed on each build, so the flags are worktree-independent (a second worktree builds in 0.71 s with one hash). A guard wipes `deps`, `.fingerprint` and `build` when more than three `xdg_desktop_portal_cosmic` `.d` files accumulate. After one full build the cache is 2.5 GB. busd's shared target is path-free and unaffected. If the disk fills, check `~/Library/Caches/leandros-ports` first.

**greetd staging.** greetd is built into a hash directory of its source inputs, and mkfs builds it when missing; see [../desktop/login.md](../desktop/login.md#login-diagnostics-and-the-greetd-build-cache).

### Data ports

- **iso-codes**: only the three tables locales-rs reads (~2 MB), from a sha256-pinned Debian
  tarball.
- **kbd-keymaps**: generated with kbd 2.10.0's `loadkeys -b`; `de` is deliberately an alias
  of `de-latin1`, because kbd's own `de` is the 7-bit DIN 66003 layout nobody writing
  `KEYMAP=de` on a UTF-8 system wants. The kernel's built-in map is Linux's
  `defkeymap.map`.

## Firefox

Firefox runs on both architectures as a native Wayland client under COSMIC, with
hardware WebRender on the GPU path, HTTP/2 and HTTP/3 browsing, FFmpeg media and PipeWire
audio.

**Sandboxes are on by default** (since 2026-11-08): the parent and fork server are unsandboxed; content, GMP (ClearKey), RDD, socket and utility processes run with `Seccomp: 2`, `NoNewPrivs: 1`, a user namespace (plus net and IPC where Firefox asks for them) and the void chroot. `LEANDROS_FIREFOX_SANDBOX=0` in `ports/firefox/firefox.sh` disables them. The kernel mechanisms are in [../kernel/namespaces.md](../kernel/namespaces.md#firefoxs-content-sandbox); the harness is `.claude/skills/run-leandros/ffsandbox.py`. `/etc/ld.so.conf` and `/etc/localtime` ship on disk because the sandbox policy reads them.

**Gecko is not compiled.** Firefox is Alpine's prebuilt package, staged by mkfs from the lock `ports/alpine/<arch>.lock` together with its closure (GTK3, NSS, fonts, system FFmpeg and `libpulse`) like every other vanilla Alpine package ([above](#how-ports-are-built)); `ports/firefox/` holds only the launcher, the prefs file, the desktop entry and the icon list. The pinned version is whatever the lock says (161.0 on the edge lock at the time of writing). Libraries Firefox `dlopen`s rather than links (FFmpeg, `libpulse`) are invisible to a `DT_NEEDED` walk, so they are named in `ports/alpine/world` explicitly. Without FFmpeg, Firefox fell back to Cisco's OpenH264 plugin, a glibc build whose load failure crashed the media process; without `libpulse` there was no audio backend.

`/bin/firefox` ([firefox.sh](../../ports/firefox/firefox.sh)) refuses to start without a GPU
renderer rather than let WebRender fall back to software, and
[leandros-policy.js (+ leandros-tuning.js)](../../ports/firefox/leandros-policy.js) holds the distro policy (updates and telemetry off, the W+X pref); stock WebRender, Fission and VA-API are left on. The launcher is thin: it refuses to start without `/dev/dri/renderD128` (exit 78; `LEANDROS_FIREFOX_ALLOW_SOFTWARE=1` overrides for debugging), switches the sandboxes off only on `LEANDROS_FIREFOX_SANDBOX=0`, and otherwise leaves Firefox's own defaults to decide WebRender, Wayland, VA-API and the process model; the distro prefs are installed as `/usr/lib/firefox/defaults/pref/leandros-*.js`. Its RDD sandbox broker can read iHD's device attributes because sysfs stages `device`, `driver`, `irq`, `resource` and `modalias` in the DRM PCI directory. The rest (I/O and
startup tuning for slow storage) is in leandros-tuning.js.

**Fewer disk writes (lane quietio, lane ffchurn).** On the PC's USB 2.0 stick a write command costs up to 1 s and stalls the whole system, so the profile writes as little as it can: the disk cache is off (`browser.cache.disk.enable` false, memory cache 256 MiB), session store snapshots every 5 minutes instead of 15 s, Safe Browsing list downloads, telemetry, Normandy/studies, search and add-on update checks, speculative prefetch and Contile are off. `security.remote_settings.intermediates.enabled=false` stops the intermediate-CA preloading churn: on a new profile Remote Settings fetches the 1771 certificate attachments of `security-state/intermediates` and caches each as an IndexedDB Blob, i.e. one file and one `fsync` per certificate (PC boot 17: files 1..380, one about every 5 s, each fsync a multi-second F2FS checkpoint). Measured on a new profile in the first 6 minutes in QEMU on example.com: aarch64 4568 to 623 fsyncs and 1993 to 49 blob files, x86_64 4533 to 671. The certificates only help TLS servers that send an incomplete chain. Two prefs that did nothing were dropped: `services.settings.server=""` (release builds ignore any override of the server URL, so it never turned Remote Settings off) and `toolkit.storage.synchronous` (the pref does not exist in Firefox 136; IndexedDB runs WAL with `synchronous=NORMAL`, so a commit does not fsync, only WAL checkpoints and Blob files do). With `f2fs.fsync=lazy` ([filesystems.md](../servers/filesystems.md#performance-on-slow-media)) the remaining fsyncs return at once.

Bringing it up was a sustained kernel-compatibility exercise; the instructive defects were:
the content process `_exit(127)`ing because `dup3` onto fds 5/6 of a socket fd was routed to
the VFS; SCM_RIGHTS of connected unix ends; `mmap` hints above 128 TiB; `ARCH_SET_GS`; a
`sendmsg` short write skipping iovecs and corrupting the stream; `RFLAGS.DF` not cleared on
x86_64 kernel entry (kernel copies ran backwards after a musl `memmove`); `MADV_DONTNEED` being
a no-op (Scudo's `calloc` returned stale memory); `CNTKCTL_EL1.EL0VCTEN` never set on aarch64
(`SIGILL` on `mrs cntvct_el0` in libjxl); a per-QEMU NIC MAC (two guests on one host shared a
MAC and reset each other's TCP); and a shared page cache for clean file pages, which brought
Firefox's working set on virgl from 4 GiB down to 2 GiB
([lane-firefox](../../artifacts/notes/lane-firefox-2026-09-27.md)).
Firefox's JIT keeps W^X: the kernel policy was kept and the content process uses Firefox's own
write-protect-code preference.

## brush

[brush](https://github.com/reubeno/brush) is built from the sibling checkout `../brush`
(override `LEANDROS_BRUSH_DIR`), not fetched into a work tree. That checkout must be upstream
`e46b4ae` plus exactly the patches in [ports/brush/patches](../../ports/brush/patches/):
`sync.sh check` verifies it (clean tree, diff against the pin equals the patches), `sync.sh
apply` resets a checkout to that state, and `build_brush` refuses an off-pin tree unless
`LEANDROS_BRUSH_UNCHECKED=1`. The check exists because one machine's checkout once lagged a
patch, so only one architecture's images had a `/bin/sh` whose `cmd & exec other` could drop
`cmd` — PipeWire went missing from aarch64 sessions only.

| Patch | Fixes |
|---|---|
| `0001` | wires the sibling `../crossterm` fork (0.29.0 plus a cursor-position-report desync fix) through `[patch.crates-io]`; the `kill` builtin (default SIGTERM, numeric `-s N`, `kill -0` as a probe — `dbus-run-session` relies on it); a background-job pid slot |
| `0002` | `consume_budget()` at the top of every loop iteration, so N builtin-only background loops cannot occupy all N tokio workers and freeze the shell |
| `0003` | job control: `fg`/`bg`/`kill %n` signal the whole process group; the terminal is given back on every pipeline failure path; `cmd &` announces a real `[n] pid` and `$!` |
| `0004` | `TryFrom<OpenFile> for Stdio` duplicates the shell's stdio instead of inheriting, so `cmd >&2` and `2>&1` go where they should when the shell's own stdio is redirected |
| `0005` | a child is `chdir`ed into the shell's tracked cwd only when the process is not already there, so `su leandro -c …` started from root's `0700` home no longer fails every command with `EACCES` |
| `0006` | `export` assigns and exports `NAME=value` / `NAME+=value` words that come out of an expansion (`export $(cat file)` used to export nothing, so the COSMIC Store never got its GPU variables) |

All of these reproduce on Linux; each patch adds upstream tests (`brush-interactive-tests`,
compat cases compared against bash), and the guest-side check is `scripts/shjobs.py`. Known
upstream limits remain: a background job whose first command is a builtin or a loop has no pid
(`$!` empty, `kill %n` fails); `jobs` shows a job killed while stopped as `Stopped` until the
next prompt; `wait <pid>` is not implemented; trapped signals (`trap … TERM`) are stored but
never delivered.

## DOOM

`doom` is [doomgeneric](https://github.com/ozkl/doomgeneric) built from the sibling
`../doomgeneric` against leandros-libc (static, `*-unknown-none`), with the shareware WAD.
Because that sibling is a shared, non-git checkout that every worktree on a machine resolves to
the same directory, the LeandrOS platform sources and Makefile live in
[scripts/vendor/doomgeneric](../../scripts/vendor/doomgeneric/) and are copied over the
sibling's whenever they differ; objects go to a per-worktree, per-arch directory and the binary
is linked atomically, and the image takes DOOM from the worktree's own `target/doom/`, never
from the shared path (which belongs to whichever tree linked last — a stale relink there once
resolved `environ` to NULL).

Under COSMIC, DOOM draws as a Wayland client (`leandros_wayland.h`) and plays sound by piping
to `pw-cat`, because PipeWire holds the single-writer audio device. On a text VT it presents
through KMS, or `/dev/fb0` as a fallback; DRM master is per VT, so both can run at once. A raw
KMS program started from a terminal inside the desktop is invisible on Linux too, which is why
the Wayland path exists rather than a kernel exception
([lane-doomvis](../../artifacts/notes/lane-doomvis-2026-10-06.md)). DOOM's General MIDI music
uses a pinned SoundFont. x86_64 audio clipping, from DOOM's own mixing, is open.

## MAME

MAME is the `mame-leandros` apk from [forain/leandros-apk](https://github.com/forain/leandros-apk) (listed in
`ports/alpine/world`; nothing is compiled by `build-all.sh`). The recipe is Alpine's `testing/mame` APKBUILD at Alpine's
version (0.285 today; autoupdate follows Alpine) plus our patch series: a musl case for bx, the LeandrOS OSD
(`src/osd/leandros/`: Wayland window or KMS page flips, evdev/`wl_keyboard` input, gamepads, PipeWire sound), an ALSA stub
header and a `drawbgfx` guard. Alpine's own mame (SDL OSD) does not run here: it links desktop `libGL.so.1`, which
`mesa-leandros` (EGL/GLES only) does not ship. The package is one static non-PIE binary with no runtime dependencies and
CI builds it per arch with a ccache that survives re-runs (a cold build needs more than one run).
Points worth knowing before touching the OSD: GENie needs `--PLATFORM` and an empty `ARCH=` in the sub-make; `USE_QTDEBUG`
must be forced to 0 before `modules.lua` runs, with a stub `qtdbg_leandros` project satisfying the unconditional link;
musl's `PAGE_SIZE` macro collides with MAME member names; version symbols need `extern const char[]`. ROM sets are zips in
`/` (`mame -rompath / <game>`); the image builder copies a local `roms/captcomm.zip` for the tests, no ROM is in any repo.

MAME's sound driver writes PCM to the kernel audio server over IPC (port discovered from the
auxv). Getting clean audio found two real bugs, neither the predicted throughput problem: no
backpressure anywhere (everything beyond the ring and spool was silently dropped — fixed with a
blocking push, which also paces MAME to exactly 100 % speed), and QEMU permanently disabling a
virtio-snd stream that underruns, recovered by a stall detector that restarts the stream
([../audio.md](../audio.md)).

## disks-rs, mkfs.fat and mkfs.xfs

AerynOS's [disks-rs](https://github.com/AerynOS/disks-rs) runs **unmodified**: its `disktester`
creates a 32 GiB sparse image, attaches a loop device, writes GPT, syncs partitions with
`BLKPG`, and formats them with `mkfs.fat` (twice) and `mkfs.xfs`. Its OS contract is small —
`/sys/class/block/<name>/…` read with `read_dir`/`read_to_string`, `/dev/loop-control` and the
loop ioctls, `BLKPG` add/delete, `seek(End(0))` for device size, `fsync` — and the kernel side
of it is the VFS block layer ([../servers/filesystems.md](../servers/filesystems.md)).

The formatters are the vanilla Alpine `dosfstools` and `xfsprogs` packages (staged from the
lock like every other Alpine package, execed by bare name). The earlier in-tree Rust
`mkfs.fat` (a `fatfs` wrapper) and `mkfs.xfs` (an XFS v5 writer) were removed when the image
switched to vanilla Alpine packages; the real tools run on the same kernel contract.

`disktester` loads its KDL scenario relative to the working directory, so it is run as
`cd /root/disks-rs && disktester`; "failed to parse KDL" means the file was not found.

## The Claude Code CLI

The Claude Code CLI runs unmodified on both architectures. What works: `claude --version`,
the interactive onboarding and login screens with working keys, and HTTPS to
`api.anthropic.com`. Any user can run it, not only root. The interactive screens were
verified as root and as `leandro`: on the text VT, in a tmux pty, and in cosmic-term on the
COSMIC desktop.

**There is nothing to build.** The npm package `@anthropic-ai/claude-code` carries no
JavaScript any more: its `bin/claude.exe` is a stub, and its postinstall copies in the native
executable from a platform package. `linux-arm64-musl` and `linux-x64-musl` hold one Bun
(JavaScriptCore) executable of about 250 MB. It is dynamically linked against musl and
needs only `libc.musl-<arch>.so.1`, so it runs in an Alpine root as it is. Neither node
nor npm is involved.

```sh
/usr/sbin/claude-code-install   # once, as root: Alpine root /opt/alpine + the latest release (CLAUDE_CODE_VERSION pins one)
claude --version                # any user: <version> (Claude Code)
claude                          # the TUI; ~/.claude lives in the caller's real home
alpine-run tmux                 # any other command of the Alpine root, as the caller
```

- **[claude-code-install](../../ports/apk/claude-code-install.sh).**
  - It stages `/opt/alpine` with `alpine-sysroot`. The packages are bash (the CLI's shell),
    curl, ca-certificates, ripgrep (its search tool) and git.
  - It downloads the musl package from `registry.npmjs.org` and checks it against the
    sha512 that npm publishes for the version (the latest unless `CLAUDE_CODE_VERSION` pins one).
  - Downloads go to a new private directory (`mktemp -d`, 0700) under
    `/opt/alpine/var/lib/claude-code`, removed at the end. The sha512 of the installed
    executable is recorded there too: a later run keeps the executable only if it still matches.
  - It unpacks the executable to `/opt/alpine/opt/claude-code/<version>/claude`. A
    *relative* link `usr/local/bin/claude` points at it, so the link resolves the same way
    inside and outside the root.
  - Set `CLAUDE_CODE_VERSION` and `CLAUDE_CODE_SHA512` to pin another release.
  - The install takes about 20 s on aarch64 (HVF) and about 50 s on x86_64 (TCG). The root
    and the executable live on the root disk, so they persist across reboots.
- **[The launcher](../../userland/claude-run/src/main.rs), `/bin/claude`.** It is a Rust
  program installed set-user-ID root (04755). `/bin/alpine-run` is a hard link to it that
  runs any command of the root instead of the CLI.
  - **Checks.** It refuses to run unless `/opt/alpine` and its `etc` are root-owned and not
    writable by anyone else.
  - **Mounts.** It mounts, idempotently, `proc` on `/proc`, `/dev`, `/tmp` and `/home` into
    the root. It also binds the caller's home when that lies outside `/home` (root's
    `/root`). Bun reads `/proc/self/exe` and aborts without it. The terminal is a
    `/dev/pts` node. AF_UNIX sockets bind only on tmpfs.
  - **Identity.** It appends the caller's `passwd` line and groups to the root's
    `/etc/passwd` and `/etc/group`, so `~`, `whoami` and `id` work.
  - **Dropping privileges.** It chroots, then drops every privilege before anything of the
    caller's runs: the caller's supplementary groups, then `setresgid` and `setresuid` to
    the real ids. It checks that `setuid(0)` and `seteuid(0)` now fail.
  - **Running the CLI.** As the caller, it changes to the caller's working directory when
    that is visible in the root (under `/home`, `/tmp` or the home). Otherwise it uses the
    home. It then runs the CLI with the caller's environment minus `LD_*`, and with
    `PATH`, `SHELL=/bin/bash`, `HOME`, `USER` and `LOGNAME` set for the root.
  - **Why setuid.** The usual Linux ways of avoiding setuid do not work here.
    - Starting the musl binary outside the root through Alpine's loader breaks Bun, which
      reads its bundled code from `/proc/self/exe`.
    - The CLI needs Alpine's bash, ripgrep and git.
    - `chroot` needs privilege, and there are no user namespaces.
- **No credential is ever placed in the image.** The network check
  ([scripts/claudecode-smoke.sh](../../scripts/claudecode-smoke.sh), step 5) uses a made-up
  API key and expects the server's `401 authentication_error`.

`scripts/claudecode-smoke.sh <arch>` is the headless end-to-end check. It boots, installs,
runs `claude --version`, drives the TUI in a pty through tmux, and makes the network check.
For the TUI it captures the screen with `capture-pane` and sends keys with `send-keys`:
Down moves the theme selection, and Enter reaches the login-method screen.

Kernel defects the bring-up found:

| Defect | Effect | Fix |
|---|---|---|
| preadv, pwritev, preadv2 and pwritev2 were ENOSYS. | Bun reads a non-blocking stdin with `preadv2(0, .., -1, RWF_NOWAIT)` and falls back to poll + read only on EOPNOTSUPP. The TUI drew its first screen and then ignored every key. | Linux semantics. RWF_NOWAIT is EAGAIN on an empty pipe or socket, and EOPNOTSUPP on terminals and devices. |
| AF_UNIX `bind` and `connect` used `sun_path` verbatim, as a host path. | A chrooted tmux could not create `/tmp/tmux-0/default`. A relative name never resolved against the cwd. | The kernel resolves the name the way `open` does: cwd, chroot and alias mounts. getsockname now returns the bound name instead of an unnamed address. |
| setfsuid and setfsgid were ENOSYS. | tmux calls them. | Both answer the effective ids. |
| After a pty hangup, `/dev/tty` opened the serial console. | A CLI left running by a killed tmux read the console and took every other keystroke from the login shell. | ENXIO, as on Linux. |
| execve ignored the set-user-ID and set-group-ID bits, and `PR_SET_NO_NEW_PRIVS` was a silent no-op. | `/bin/claude` ran with its caller's ids, so as `leandro` it failed with "Mount failed". | Linux semantics. The saved ids follow the effective ids, auxv carries the real ids and `AT_SECURE`, no_new_privs is honoured, and chown drops the bits. |
| statx left uid/gid, the times and the device numbers zero. tmpfs `fstat` answered uid 0. | As `leandro` the CLI refused its own `/tmp/claude-1000` as "owned by uid 0". | Both report the real owner. |
| The console font drew `?` for everything outside ASCII. | The onboarding art and the selection marks were unreadable. | Generated box-drawing, block and shade glyphs, plus bitmaps for the common UI symbols ([drivers/src/glyphs.rs](../../drivers/src/glyphs.rs)). |

## See also

- [README.md](README.md), [libc.md](libc.md), [programs.md](programs.md)
- [../desktop/README.md](../desktop/README.md) — how the COSMIC ports fit together
- [../graphics/mesa.md](../graphics/mesa.md) — Mesa drivers and patches in depth
- [../getting-started/building.md](../getting-started/building.md) — sibling repositories and build flags

## GStreamer (ports/gstreamer)

Alpine repackage, same recipe as `ports/pipewire` (`build-in-alpine.sh` in a container of the target
architecture, closure walk; ELFs unmodified, the runtime libc is Alpine musl). It stages `usr/lib/gstreamer-1.0` (53 plugins: no alsa/pulse/v4l2/soup/gtk/gl),
`gst-plugin-scanner`, and `clip-mpeg4-vorbis.mkv` (30 s, MPEG-4 + Vorbis, generated in the container).
GLib and FFmpeg are byte-identical to the copies the Firefox and PipeWire ports already stage, so the
image grows by about 46 MiB (aarch64; the staged tree is 119 MiB before overlap).

- `autoaudiosink` finds no sink (pipewiresink has rank NONE, there is no pulse/alsa plugin): the
  `.desktop` file launches `env GST_PLUGIN_FEATURE_RANK=pipewiresink:PRIMARY cosmic-player`.
- `gst-launch-1.0` needs `/usr/bin` on `PATH` (the serial shell's default `PATH` lacks it).
- Verified on aarch64 only (QEMU, virgl): `gst-inspect-1.0` lists 53 plugins / 1007 features, a 30-buffer
  `videotestsrc ! fakesink` and the clip's demux/avdec_mpeg4/vorbisdec chain run, and
  `filesrc ! matroskademux ! vorbisdec ! audioconvert ! audioresample ! pipewiresink` streams into
  `leandros_output` (cycles=424 in 7 s). x86_64 is not built or tested.
- **Patched port: gst-plugin-pipewire (vendored 1.6.12, rebased to match Alpine's PipeWire).** The plugin is rebuilt from vendored sources
  (`ports/gstreamer/data/gst-pipewire-1.6.12`, built by `build-in-alpine.sh`) with a deadlock patch:
  `on_param_changed` holds the PipeWire thread-loop lock while it waits for the buffer pool to activate,
  and the pool activation needs `setcaps`, which needs that same lock; additionally `do_start` could lose
  its wake-up. With the patch `playbin ... audio-sink=pipewiresink` (what cosmic-player uses) reaches PLAYING
  and cosmic-player plays with sound (aarch64: cycles 1 -> 1880 in 30 s, no panics). Image size is unchanged
  (~46 MiB). See `artifacts/notes/lane-gstport-2026-10-30.md`.
