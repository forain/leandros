# Building

[`scripts/build-all.sh`](../../scripts/build-all.sh) builds everything (run it from the repository root; for what is missing in a public checkout see [prerequisites](prerequisites.md#what-a-public-checkout-can-build)) — the kernel, the in-tree userland, the ported software — and writes three disk images per architecture. Always build **release**; there is no supported debug build.

## Usage

```sh
./scripts/build-all.sh                       # both architectures (default)
./scripts/build-all.sh --arch aarch64        # one architecture (aarch64 | x86_64 | both)
./scripts/build-all.sh --arch aarch64 --rpi5 # Raspberry Pi 5 kernel features
./scripts/build-all.sh --arch aarch64 --raspi4b # QEMU raspi4b / SDHCI test path
./scripts/build-all.sh --arch x86_64 --nvidia # x86-64 kernel with the OpenRM NVIDIA driver
./scripts/build-all.sh --help
```

`--nvidia` builds `libnvrm.a` first (`ports/openrm/build.sh`, which fetches the pinned OpenRM source on first use) and enables the kernel's `nvidia` feature; see [PC hardware](../hardware/pc.md). `--rpi5` selects the BCM2712 UART, GIC and MMU addresses and links the direct-boot kernel at the Pi firmware's load address; see [Raspberry Pi 5](../hardware/raspberry-pi-5.md). Every x86_64 image carries the GSP firmware for it, so the first x86_64 build of a machine downloads NVIDIA's 358 MB installer once and keeps two files of it (`ports/openrm/fetch.sh firmware`, pinned hashes, cache `~/.cache/leandros/openrm`); `LEANDROS_OPTIONAL_PORTS=openrm-firmware` builds without.

A full build from clean takes from several minutes on a fast machine to most of an hour on a small laptop; incremental builds are much shorter. The container-staged ports are the slow first step and are skipped while up to date.

## What the build does

**A failed step fails the build.** `build-all.sh` ends with `BUILD FAILED: <step> (exit N)` on any failing step, and the final kernel, direct-boot kernel and initrd must exist for it to succeed; a port that fails stops the build too, unless `LEANDROS_OPTIONAL_PORTS` names it (comma-separated, for example `leandros-installer`); a missing sibling checkout only warns. Callers that pipe the script (`| tail`, `| tee`) see the pipe's status, so use `set -o pipefail` or `PIPESTATUS`.

**COSMIC comes from packages** (`cosmic-leandros` in the Alpine lock). `LEANDROS_COSMIC_FROM_SOURCE=1` cross-builds it from `../cosmic-epoch` instead. Those builds, and the installer GUI in every build, go through a binary cache keyed by a hash of the build scripts, patches, sources, cargo config, toolchain, environment and the sysroot it links (`scripts/lib/cosmic-cache.sh`). A hit copies the cached binaries and does not run cargo; the log shows `[cosmic-cache] hit|miss`. Anything uncertain is part of the key, because a wrong reuse is worse than a rebuild, and the apps build one cargo target directory per libcosmic revision.

Once per run it downloads and caches the Limine bootloader binaries (version 11.4.1, in `.limine-cache/`), builds the input-stack shims (`libseat`, `libudev`, needs the clang/lld toolchain) and, when `../doomgeneric` exists, stages the SoundFont. Then, for each architecture:

1. **In-tree userland** (`scripts/build-userland.sh --release`): the programs and regression suites under `userland/`, plus the C conformance tests `udptest` and `syscalltest` (the build runs `scripts/toolchain/ensure.sh <arch>` first and fails with a fix-it line if the clang/lld toolchain or its locked musl sysroot is missing; see [prerequisites](prerequisites.md#the-clanglld-musl-cross-toolchain)).
2. **Ported software and test programs with their own build**: DOOM, PipeWire, GStreamer, libflatpak, the locked Alpine packages (Firefox, COSMIC, MAME, Mesa and others) and firmware, the GPU test tools, apk-tools, `bottom`, brush, coreutils, `spawnwedge`, `killmt` and similar tests, sudo-rs, sshd, `espctl`, the installer, disks-rs's `disktester`, then the D-Bus session package (busd, `dbus-run-session`, `session.conf`), the system-bus services (`ports/sysbus`) and the AppStream data. The kernel is compiled beside these steps.
3. **initrd** — a `newc` CPIO holding `/bin/init` and, for any driver configured `=m`, `lib/modules/<build-id>/` ([loadable modules](../kernel/modules.md)); everything else comes from the root file system. It is written uncompressed (`initrd-<arch>.cpio`) and copied to `initrd-<arch>.cpio.gz`, because the kernel's initrd parser does not decompress. `scripts/mkinitrd.py` writes it: the same files always give the same bytes.
4. **Kernel**, compiled once and linked twice ([below](#kernel-builds)) with `-Z build-std=core,alloc` against the custom target spec `targets/<arch>-unknown-kernel.json`:
   - the **standard** kernel, linked with `linkers/<arch>.ld`, booted by Limine → `target/final-<arch>/kernel`;
   - the **direct-boot** kernel, linked with `linkers/<arch>-direct.ld` → `target/final-<arch>/kernel-direct`, plus a flat binary `kernel-direct.bin` (and, on x86-64, a 32-bit ELF `kernel-direct-32.elf`) when `llvm-objcopy`/`rust-objcopy` is installed.
5. **Boot image** `leandros-limine-<arch>.img` — 512 MiB, one GPT EFI system partition (FAT32, label `LEANDROS`) holding Limine's EFI loader, `kernel.elf`, the initrd and [`limine/limine.conf`](../../limine/limine.conf). It boots with UEFI only; a disk that also starts from an old BIOS is made by `scripts/write-usb.sh x86_64` (a stick, or `--image <file>`). On x86-64 a `.vdi` copy is written when `VBoxManage` exists.
6. **Root volume** `f2fs-data0-<arch>.img`, written by [`scripts/mkfs-f2fs-populated.py`](../../scripts/mkfs-f2fs-populated.py): the full userland — shell, coreutils, test binaries, Mesa, the COSMIC session set, Firefox, accounts in `/etc/shadow`. It is sized from its content and then doubled, so it ships about half free (roughly 3.5 GiB per architecture with everything staged).
7. **Home volume** `f2fs-data1-<arch>.img` — the persistent `/home` (f2fs label `leandros-home`, written by [`scripts/mkfs-f2fs-home.py`](../../scripts/mkfs-f2fs-home.py)): 8 GiB sparse, seeded with the home skeleton (`/home/leandro`, `/home/cosmic-greeter`). Created only when missing and **never rewritten by a build**, so Claude Code credentials, the Firefox profile and COSMIC settings survive rebuilds. An old-layout data1 (a clone of the root, mounted at `/data` before 2026-10-15) is replaced once, with a message. `--reset-home` (or `LEANDROS_RESET_HOME=1`) recreates it.

### Two build gates

- **Kernel stack frames.** Both kernels are linked with `-Z emit-stack-sizes`, and [`scripts/check-stack-frames.py`](../../scripts/check-stack-frames.py) fails the build if any function's frame exceeds **48 KiB**. Kernel stacks are 128 KiB with no guard page; an oversized frame does not fault, it overwrites the neighbouring buddy allocation and the corruption surfaces somewhere else entirely. A 156 KB frame in `f2fs::mount` (and a 72 KB one in `sys_umount2`) once spent a day looking like a host-dependent boot failure. The largest legitimate frame is about 34 KB (`vfs_close_all_for`, inflated by LTO inlining). See [scheduler](../kernel/scheduler.md).
- **Stale staging.** Every payload the image takes from a port is regenerated from tracked source on each build, and the image builder refuses to write an image whose staged D-Bus payload is older than its source (`verify_dbus_staging`). A `.service` activation once sat in the repository and in no image for two days while a boot test that only asked "does the desktop come up" called it green. A failing port step stops `build-all.sh`, and the image step refuses stale files: never silent in either place.

## Kernel configuration (Kconfig)

Which drivers are built in, left out or built as loadable modules is decided by a Linux-style Kconfig tree ([Kconfig](../../Kconfig), [drivers/Kconfig](../../drivers/Kconfig)) and a `.config` file:

```sh
./scripts/menuconfig.sh [--arch x86_64|aarch64]            # interactive TUI, edits ./.config
./scripts/menuconfig.sh defconfig x86_64_laptop --arch x86_64   # start from configs/<name>_defconfig
./scripts/menuconfig.sh olddefconfig                       # fill symbols added since .config was written
```

The shipped defconfigs are in [configs/](../../configs) (`x86_64`, `aarch64`, `x86_64_laptop`, `rpi5`, `rpi5_usbroot`, `raspi4b`); `INTEL=1` builds x86-64 with `x86_64_laptop`. A `.config` is put on top of the target's defconfig. `CONFIG_MODULES` is unset, so no driver is a module unless you ask. `=m` needs `CONFIG_MODULES=y` and makes the build also produce `.kmod` files in the initrd and fail on a build-id mismatch ([bidcheck](../kernel/modules.md#8-testing)). The full story, including the kernel-side stubs for `=n`/`=m`, is in [Loadable kernel modules](../kernel/modules.md).

## Release builds only

Always build release targets. Debug builds hang or crash early in boot — they need far larger kernel stacks than the release profile, and their symbols desynchronise from the running image. Nothing in the scripts produces or tests a debug kernel, and no result obtained on one should be trusted.

## Alpine packages and container-staged ports

Most third-party userland is **vanilla Alpine packages**: Firefox and its closure, git, ripgrep, PipeWire/WirePlumber, FFmpeg, podman and about 150 others. They are not built or repackaged in a container: `ports/alpine/<arch>.lock` pins every resolved package (version and sha256) and `scripts/mkfs-f2fs-populated.py` installs the locked `.apk` files straight into the image on the host, with real `/lib/apk/db` records ([ports.md](../userland/ports.md#how-ports-are-built)). `scripts/alpine-lock.py refresh` re-resolves the lock against Alpine's index (the first line of `ports/alpine/toolchain.lock` names the release; the image tracks the rolling `edge`) and `fetch` fills the cache in `~/.cache/leandros/apk` (`LEANDROS_APK_CACHE`), so a build with a warm cache is offline. Packages with LeandrOS patches come from the public `leandros` repository, [forain/leandros-apk](https://github.com/forain/leandros-apk), whose index is signature-checked against `ports/apk/keys`; `LEANDROS_APK_URL` points a build at a `file://` mirror. A few ports still stage through a container of the target architecture (PipeWire's session pieces, GStreamer, libflatpak); every such step goes through one retrying helper that keeps per-attempt logs and reports the real error, the first run takes minutes because the foreign architecture runs under emulation, and afterwards a port is skipped while its `ports/<name>/out/<arch>/.stamp` is newer than the port's scripts.

When no container tool answers within `LEANDROS_CT_TIMEOUT` seconds (default 20), or the staging run fails, the build reuses a previously packaged tree: this worktree's `ports/<name>/out/<arch>`, then the main checkout's, then `$LEANDROS_ARTIFACTS/<name>-out/<arch>`. The tree must match the port's sources; `LEANDROS_ALLOW_STALE_PORTS=1` accepts an older one. With none of those it stops loudly — an image silently missing its audio stack is worse than a clear error.

| Variable | Effect |
|---|---|
| `LEANDROS_SKIP_PIPEWIRE=1`, `LEANDROS_SKIP_GSTREAMER=1`, `LEANDROS_SKIP_APK=1` | Build an image without that component |
| `LEANDROS_PIPEWIRE_REBUILD=1`, `LEANDROS_GSTREAMER_REBUILD=1` | Force the container run even when up to date |
| `LEANDROS_COSMIC_FROM_SOURCE=1` | Cross-build COSMIC and its portal instead of taking the packages; only then `LEANDROS_SKIP_PORTAL`, `LEANDROS_PORTAL_REBUILD` and `LEANDROS_PORTAL_BACKEND=<file>` (a prebuilt `xdg-desktop-portal-cosmic`) matter |
| `LEANDROS_OPTIONAL_PORTS=<name,...>` | Ports whose failure only warns |
| `LEANDROS_ALLOW_PARTIAL_IMAGE=1` | Write a root image without a shell or coreutils instead of stopping |
| `BUILD_JOBS=<n>` | Independent steps at once (default 2 with four or more CPUs, else 1) |
| `LEANDROS_CT_TIMEOUT=<s>` | Container probe timeout |
| `--kconfig NAME` (repeatable), `LEANDROS_KCONFIG="NAME ..."` | Append `configs/NAME.config` to the kernel config after the defconfig and `.config`: test variants such as `kvm` (`CONFIG_KVM=y`); release builds never pass it. `fleet run --kcfg <name>` does this on the farm ([workflow](../development/workflow.md#locks-the-regress-farm-and-lane-discipline)) |
| `LEANDROS_APK_LOCKED=1` | Build exactly the committed `ports/alpine` locks: `build-all.sh` does not follow Alpine when a pinned version is gone (speed tests set it, a FleetCI build implies it; the cache may serve the version, otherwise the build stops and says to run `scripts/alpine-pins.py follow`). Without it a vanished pin runs `follow` and the build uses the upgraded packages ([ports.md](../userland/ports.md#how-ports-are-built), "Following Alpine") |
| `LEANDROS_APK_URL`, `LEANDROS_APK_MIRROR`, `LEANDROS_APK_CACHE` | Where the `leandros` APK repository is read from (default the public one, or a `file://` mirror), where `alpine-lock.py mirror` writes one, and the `.apk` cache |
| `LEANDROS_F2FS_SIZE_MIB=<n>`, `LEANDROS_OVERLAY=<json>` | Force the exact root image size (a partition-sized image, as the Pi's 16 GiB root) and carry device-specific files into a fresh root |
| `KMOD_ONLY=1` | Build only the kernel, the modules, the initrd and the boot image; the userland must have been built before. A kernel compile error still fails the build (`scripts/test-build-kernel-error.sh` injects one and checks the exit code) |
| `LEANDROS_STEP_CACHE=0` | Run every build step, also those with unchanged inputs ([below](#what-an-unchanged-tree-costs)) |
| `LEANDROS_BRUSH_DIR` | Build brush from another checkout |
| `LEANDROS_BRUSH_UNCHECKED=1` | Build an off-pin brush (local brush development) |
| `RPI5_USBROOT=1` (with `--rpi5`) | Build the Pi 5 profile without the SD driver (`configs/rpi5_usbroot_defconfig`) for a USB-stick root; the kernel tag gets a `-usbroot` suffix |
| `LEANDROS_KERNEL_TAG=<tag>` | Replace the default build tag (revision, dirty flag, UTC time) that appears in `uname -v` (at most 103 characters; `uname -v` shows the first 61); the device update script looks for it. `scripts/kernel-tag.py` writes it into the linked kernel, so another tag compiles nothing |
| `LEANDROS_LIBFLATPAK_REBUILD=1`, `LEANDROS_SKIP_LIBFLATPAK=1` | Force or skip staging the `libflatpak` port that `cosmic-store` links |
| `LEANDROS_ARTIFACTS` | The out-of-tree staging directory (default `~/code/leandros-artifacts`); the device scripts take their lock script `orch/box/lock3.sh` from it (`LOCK3` names another one). Some scripts use the default path whatever this says, so keep it there or link it |

The brush pin check exists because an unpatched `../brush` once shipped a `/bin/sh` whose `cmd &` was still an unstarted in-process task when the next command ran, so `daemon & exec session` dropped PipeWire from the session — on one architecture only, because only one machine's checkout lagged. Fix a mismatch with `ports/brush/sync.sh apply ../brush`.

## SoundFont

When the DOOM sibling checkout is present, the build downloads the pinned [Fluid R3 3.1 SoundFont source archive](https://deb.debian.org/debian/pool/main/f/fluid-soundfont/) (about 129 MiB) for General MIDI music. The 142 MiB `FluidR3_GM.sf2`, its original MIT licence (`COPYING`) and attribution (`README`) are cached under `${XDG_CACHE_HOME:-$HOME/.cache}/leandros/soundfonts` and installed in `/usr/share/soundfonts` on both architectures. Cached files are SHA256-verified; later builds need no download. To stage them separately, run `python3 scripts/soundfont.py`.

## What an unchanged tree costs

A second build of the same tree takes under 10 seconds: every step asks `scripts/stepcache.py` whether one of its inputs changed and is skipped when none did. The log says `<step>: nothing changed`, or `<step>: runs (<the first difference>)`; `python3 scripts/stepcache.py why <step>-<arch>` answers the same question later, and `ls target/steps` lists the steps.

- **Inputs are compared by content**, never by time alone: the step's sources, with every `path =` dependency of a cargo package and every file cargo's dep-info names; the build scripts, compiler wrappers, `rust-toolchain.toml`, the musl sysroot; the compilers themselves with the shared libraries they load; and the environment variables that can matter (`LEANDROS_*`, `CARGO_*`, `RUST*`, `CC*` and similar). The packer of the root image has inputs all over the machine, so it records what it opened, looked for and listed: a file that was missing and is there now counts as a change.
- **Outputs are compared too.** A step whose output is missing or was modified (a guest wrote to the image) runs again, so deleting an image always means "build it".
- A step that runs too often only costs time: cargo and the port scripts then find nothing to do. `LEANDROS_STEP_CACHE=0` runs every step.
- A new step in `build-all.sh` that reads anything outside these inputs must name it (`--in`, `--crate`, `--env`; `scripts/stepcache.py` has the list). **The host suite `stepaudit` finds a forgotten one:** it runs `LEANDROS_STEP_AUDIT=1 ./scripts/build-all.sh` on a copy of the tree, where every step starts with empty build directories (`--own`) under `strace`, and fails when a step opened, looked at or looked for a file of the tree, its siblings, the artifacts or the caches that is no declared input and that it had not made itself before. Environment variables are not seen by it.
- A port failure that `LEANDROS_OPTIONAL_PORTS` allows is not recorded: the next build tries again.
- An x86_64 image needs NVIDIA's GSP firmware, which the first build downloads (358 MB, kept in `~/.cache/leandros/openrm`). Without a network and without that cache the build stops and says so; `LEANDROS_OPTIONAL_PORTS=openrm-firmware` builds an image without it.

The host suite `fastbuild` builds twice and fails when the second build compiles anything, runs a step or takes a minute, and checks every kind of kernel input; `fastbuildfull` does it with every program and checks which steps one changed file makes due. `scripts/stepcache_test.py` checks each kind of change in a small tree.

## Kernel builds

The standard (Limine) and the direct-boot kernel are one compile and one fat LTO: `scripts/kernel-link.sh`, the linker of the kernel builds, links the same objects a second time with the direct-boot linker script (`<output>.direct` beside cargo's binary). Cargo decides whether anything is stale; `kernel/build.rs` tells it about the linker scripts, which rustc does not track. With unchanged kernel sources nothing is compiled or linked. Both links put the hot functions of `linkers/hot-order.txt` first, in the order of that list (`scripts/kernel-order.py`), so a change elsewhere does not move them: moved code alone gave up to 4 % in speed tests.

Every cargo call of the build compares sources by content (`CARGO_UNSTABLE_CHECKSUM_FRESHNESS=true`, set by `build-all.sh` and by the scripts that are also run alone: `sshd-unit.sh`, `kmod-build.sh`, `m7z2-kernel-only.sh`, `ports/openrm/build-kernel.sh`), so a file put back with an old time is noticed and a new time alone compiles nothing. What a `build.rs` names with `rerun-if-changed` still goes by time; the kernel's linker scripts and `libnvrm.a` are passed as checksums for that reason. A cargo call typed by hand goes by times unless you set the variable.

The build tag is no compile input. It is a fixed 104-byte field (`kernel/src/buildtag.rs`) that `scripts/kernel-tag.py set` fills in after the link; the flat binary and the ELF32 are made from the tagged ELF. A build that changes neither the revision nor the kernel keeps its tag, so the images stay the same too. A kernel built with plain `cargo build` says `dev`.

The GNU build-id is computed by the linker before the tag is written, so **two commits with the same kernel code have the same build-id**: it names the code and its addresses, which is what a module is linked against, not the commit (`uname -v` names that). When a build has loadable modules, a digest of everything they are made from (`scripts/kmod/digest.sh`; `kmod-build.sh` fails when the compiler read a file it does not cover) is mixed into the id, because the modules live in `/lib/modules/<build-id>/` on the root disk and a device must not go on using old files of the same directory.

## Stale-output guards (December 2026)

When the sysroot or toolchain inputs change, `build-all.sh` wipes the musl userland target directories (`scripts/toolchain/sysroot_guard.py`) and `scripts/stale_check.py` refuses binaries stamped with another sysroot; target directories created by a build are stamped before packing. Kernel configuration gained tristate options for loadable file systems (`XFS_FS`, `FUSE_FS`, `OVERLAY_FS`, default `y`) and `MT7921` (default `n`); `configs/xfsmod.config` and `configs/ovlmod.config` are overlays that build them as modules. `CONFIG_KVM=y` is now the default of the x86-64 configuration (see [../kernel/kvm.md](../kernel/kvm.md)).

## Image provenance pitfalls

The images are build outputs, and `run-qemu.sh` boots whatever the last build wrote, whatever the checkout now says. Several hours have been lost to booting the wrong bits:

- **Board builds overwrite the virt image.** `--rpi5` and `--raspi4b` write the same `leandros-limine-aarch64.img` path as a normal build. Booting that image on QEMU `virt` faults before producing any output at all — the kernel dies setting up a UART that does not exist on `virt` (`X19 = 0xffff0000fe201000`, the BCM PL011 base). **If an AArch64 `virt` boot is silent, check image provenance first** and rebuild without the board flag.
- **A stale image after a pull.** A checkout moved forward without a rebuild boots old code. `run-qemu.sh` now prints `STALE IMAGE` when the boot image is older than the last commit touching kernel, server, userland, port or image-building sources. (A 16-September image, still softpipe-only, once cost 5–30 s per greeter keystroke and was read as a viewer problem.)
- **Port staleness is by content hash.** Each port's staged output records a `.srchash` of its sources, and `build-all.sh` (through `leandros_port_fresh`) rebuilds or refuses a tree whose hash no longer matches, instead of trusting mtimes. That matters when port trees staged on another machine are reused.
- **Shared siblings are shared state.** `../doomgeneric` is one directory for every worktree on a machine; a binary built there is owned by whichever tree linked it last. The build therefore uses a per-worktree, per-architecture object directory, links atomically, and takes DOOM from this tree's `target/doom/`. If DOOM misbehaves, check that the build log says `doom: target/doom/doom-<arch>`.
- **The root is rebuilt, `/home` is kept.** Every build rewrites `f2fs-data0` (anything written to the root is lost) and keeps `f2fs-data1`, the `/home` volume. `./scripts/build-all.sh --reset-home` starts `/home` over. All f2fs volumes use Linux's on-disk node layout (`LeandrOS lxnode2`); a `/home` image in the old LeandrOS-private layout, which the kernel no longer mounts, is moved aside to `f2fs-data1-<arch>.img.legacy` and recreated empty by the next build or run. Automated runs boot a throwaway clone of it. See [testing](../development/testing.md#fresh-images).
- **Never rebuild while a QEMU booted from the same tree is running** — the build rewrites the images under it.
- **Manually injected files do not survive.** A rebuild regenerates the initrd and every image, wiping anything copied in by hand.

For running several builds in parallel (one per worktree), see [workflow](../development/workflow.md#build-outputs-and-image-provenance).

## See also

- [Prerequisites](prerequisites.md)
- [Running](running.md)
- [Conventions](../development/conventions.md) — release-only, Limine revision 6.
- [Boot](../kernel/boot.md) — what the kernel does with these images.
