# Workspace layout

The repository is one Cargo workspace for the kernel and its crates, a second workspace for in-tree userland programs, build recipes for third-party software under `ports/`, and a set of sibling repositories next to the checkout that the build compiles from source.

## Kernel workspace crates

The root [`Cargo.toml`](../../Cargo.toml) lists these members. The release profile uses `lto = true`, `opt-level = 3` and `panic = "abort"`.

| Crate | Purpose | Handbook |
|---|---|---|
| [`kernel`](../../kernel) | Entry point (`kernel_main`), the syscall dispatcher and Linux personality, init-time server registration, kernel log | [kernel](../kernel/README.md), [syscalls](../kernel/syscalls.md) |
| [`mm`](../../mm) | Buddy allocator, slab allocator, VMM and VMAs, page tables, copy-on-write, page cache | [memory](../kernel/memory.md) |
| [`sched`](../../sched) | Preemptive SMP scheduler, context switch, clone/fork, futexes, signals, credentials, watchdog and lock tracking, user-copy accessors | [scheduler](../kernel/scheduler.md), [processes](../kernel/processes.md) |
| [`ipc`](../../ipc) | Port table, message types, direct port handlers, `Channel` abstraction | [IPC](../kernel/ipc.md) |
| [`capability`](../../capability) | Capability handle types passed in message slots | [IPC](../kernel/ipc.md) |
| [`elf`](../../elf) | ELF64 parser and loader: `ET_EXEC`, `ET_DYN` at a load bias, `PT_INTERP` | [processes](../kernel/processes.md) |
| [`boot`](../../boot) | Multiboot2, Limine and Device Tree (FDT) parsers producing `BootInfo` | [boot](../kernel/boot.md) |
| [`arch/x86_64`](../../arch/x86_64) | GDT/TSS, IDT, APIC/x2APIC, IOAPIC, PIC, SYSCALL entry, SMP, timer, RTC | [x86-64](../kernel/arch-x86_64.md) |
| [`arch/aarch64`](../../arch/aarch64) | MMU, exception vectors, GICv2/GICv3, generic timer, PL011 UART, SMP via PSCI | [AArch64](../kernel/arch-aarch64.md) |
| [`kvm`](../../kvm) | The host-tested half of `/dev/kvm`: ABI constants, stage-2 tables, the software vGIC, dirty ring, ESR decode | [KVM](../kernel/kvm.md) |
| [`drivers`](../../drivers) | KMS and the DRM device layer, GPU drivers (virtio, i915, V3D), virtio (sound, block, net, input, rng), framebuffer console, serial, PCI, NVMe, SDHCI, Ethernet and Wi-Fi, HD Audio, USB mass storage and HID glue, I2C/SMBus, thermal, Raspberry Pi blocks | [drivers](../hardware/drivers.md), [graphics](../graphics/README.md) |
| [`drivers/usb`](../../drivers/usb) | xHCI host controller | [PC hardware](../hardware/pc.md) |
| [`drivers/wifi`](../../drivers/wifi) | mac80211 and virtio-wifi | [drivers](../hardware/drivers.md) |
| [`servers/vfs`](../../servers/vfs) | Virtual file system: fd tables, open file descriptions, mounts and mount namespaces, pipes, eventfd/timerfd/signalfd/inotify, the device-number table and the block-device layer | [VFS](../servers/vfs.md) |
| [`servers/fscore`](../../servers/fscore) | The shared file-system layer: `Serve`, dentry and attribute caches, page-cache I/O, mount API, stacking, synthetic trees | [fscore](../servers/fscore.md) |
| [`servers/memfs`](../../servers/memfs), [`servers/procfs`](../../servers/procfs), [`servers/sysfs`](../../servers/sysfs) | tmpfs and `/dev`, the `/proc` families on synthetic trees, `/sys` | [fscore](../servers/fscore.md) |
| [`servers/xfs`](../../servers/xfs), [`servers/ext4`](../../servers/ext4), [`servers/fat`](../../servers/fat) | xfs, ext2/3/4, and FAT12/16/32 plus exFAT; each mounts read-only unless `xfs.rw=1`, `ext4.rw=1` or `fat.rw=1` is on the kernel command line | [file systems](../servers/filesystems.md) |
| [`servers/overlay`](../../servers/overlay) | overlayfs over any fscore layers | [file systems](../servers/filesystems.md) |
| [`servers/nfs`](../../servers/nfs), [`lib/nfs4`](../../lib/nfs4) | NFS 4.2 client: the file system and the protocol (`CONFIG_NFS_FS`, off by default) | [NFS client](../servers/nfs.md) |
| [`servers/fuse`](../../servers/fuse) | FUSE: `/dev/fuse` (10:229), protocol 7.40, `fuse`/`fuse.<sub>` mounts | [VFS](../servers/vfs.md#other-in-vfs-filesystems) |
| [`servers/f2fs`](../../servers/f2fs) | F2FS file system — persistent storage on virtio-blk, SD or USB | [F2FS](../servers/f2fs.md) |
| [`servers/xattr`](../../servers/xattr) | Shared xattr and POSIX ACL contract: codec, namespace gates, the one access evaluator | [file systems](../servers/filesystems.md), [security](../servers/security.md) |
| [`servers/drm`](../../servers/drm) | DRM server: Linux DRM ioctls, KMS, PRIME, fences | [DRM/KMS](../graphics/drm-kms.md) |
| [`servers/evdev`](../../servers/evdev) | Linux-compatible input event server (`evdev-server`; a dependency of `kernel` and `drivers` rather than a workspace member) | [input](../input.md) |
| [`servers/pipewire`](../../servers/pipewire) | Kernel audio server backing `/dev/pipewire` | [audio](../audio.md) |
| [`servers/tty`](../../servers/tty) | TTY server: line discipline, job control, PTYs, virtual terminals, POSIX timers | [tty and VT](../servers/tty-and-vt.md) |
| [`servers/net`](../../servers/net) | Network server: smoltcp TCP/IP, DHCP, ICMP, and a full AF_UNIX implementation | [networking](../servers/networking.md) |
| [`servers/libc-shim`](../../servers/libc-shim) | In-kernel glue backing the userspace libc | [libc](../userland/libc.md) |
| [`lib`](../../lib) | `align_up`/`align_down` and other utilities shared across crates | — |

Loadable-module support has its own `lib/` crates: [`lib/kmod-abi`](../../lib/kmod-abi) (the module/kernel ABI types), [`lib/kmod-elf`](../../lib/kmod-elf) (the module ELF loader and relocator), [`lib/kmod-kapi`](../../lib/kmod-kapi) (the kernel API shim modules link against), [`lib/kmod-rt`](../../lib/kmod-rt) (the module runtime), [`lib/kmod-fs`](../../lib/kmod-fs) (the ABI of file-system modules) and [`lib/kmod-gpu`](../../lib/kmod-gpu) (the DRM/KMS shims shared by GPU modules). [`lib/bt-host`](../../lib/bt-host) is the host-side Bluetooth stack shared by `userland/btd` and `userland/bthid`, and [`lib/netctl-abi`](../../lib/netctl-abi) the `/dev/netctl` ABI. Each driver built as a module is a crate under [`modules/`](../../modules) (block, network, Wi-Fi, USB, sound, GPU, sensor and I2C drivers, the file systems `f2fs`, `xfs`, `ext4`, `fat`, `fuse` and `overlay`, `usbfs`, `kvm`, the test modules `hello` and `hellofs`, and the deliberately broken `kmbad-*` crates and `scripts/kmod/fixtures/*` that the module regress and unload tests load). Many drivers also have a sibling `*-tests` host crate (for example `drivers/bt-tests`, `drivers/v3d-tests`, `drivers/brcmf-tests`) that runs their logic on the build host. See [kernel modules](../kernel/modules.md).

Pure logic that is tested on the host lives in `lib/` crates of its own: [`lib/fscrc`](../../lib/fscrc) (CRC32 and CRC32C), [`lib/xfs-core`](../../lib/xfs-core) and [`lib/xfs-log`](../../lib/xfs-log) (the xfs reader and the Linux-format transaction writer), [`lib/fat-core`](../../lib/fat-core), [`lib/ext4-core`](../../lib/ext4-core), [`lib/mntopts`](../../lib/mntopts) (`/etc/fstab` lines and mount option lists), [`lib/modconf`](../../lib/modconf) (`modprobe.d` parsing), [`lib/batpolicy`](../../lib/batpolicy) (the low-battery policy of init and the upower service), [`lib/hevcparse`](../../lib/hevcparse), [`lib/cputopo`](../../lib/cputopo) (CPU topology and caches from CPUID, ACPI or the device tree), [`lib/lockdep-core`](../../lib/lockdep-core) (the lock-order checker) and [`lib/instsetup`](../../lib/instsetup) (the account and system setup of the installer).

Sandboxing uses two more `lib/` crates: [`lib/seccomp-bpf`](../../lib/seccomp-bpf) (the classic-BPF checker and interpreter behind seccomp) and [`lib/ebpf-cgdev`](../../lib/ebpf-cgdev) (the eBPF verifier and interpreter for cgroup device programs); [`lib/abi-noop`](../../lib/abi-noop) holds the answers to system call options without an implementation; see [namespaces](../kernel/namespaces.md). [`lib/sockfilter`](../../lib/sockfilter) is the classic-BPF checker and interpreter for the filters of [packet sockets](../servers/networking.md#packet-sockets).

[`drivers/nvidia`](../../drivers/nvidia) (`nvidia-rm`) is an optional kernel dependency behind the `nvidia` feature (x86-64 only): the OS-interface shim for NVIDIA's open GPU kernel modules ([PC hardware](../hardware/pc.md)).

## Other top-level directories

| Path | Contents |
|---|---|
| [`userland/`](../../userland) | In-tree programs (including the Bluetooth daemon `btd` and HID bridge `bthid`) and regression suites, as their own Cargo workspace ([`userland/Cargo.toml`](../../userland/Cargo.toml)); linked against `leandros-libc` or static musl (`userland/muslrt`). A few (`spawnwedge`, `killmt`) are std/musl crates with their own `build.sh`. See [programs](../userland/programs.md) and [testing](../development/testing.md). |
| [`ports/`](../../ports) | Build recipes and integration files for third-party software: Mesa, D-Bus/busd and the system-bus services, COSMIC components, greetd and the PAM stacks (`pam-rundir`), `sudo-rs`, input-stack shims (libseat, libudev), PipeWire, GStreamer, Firefox, the desktop portal, `podman` and the Alpine package set (`ports/alpine`, `ports/apk`, `libflatpak`, `appstream-alpine`), the installer, brush, `e2fsprogs`, `git`, OpenRM. Each has its own README. See [ports](../userland/ports.md). |
| [`Kconfig`](../../Kconfig) and `drivers/Kconfig` | The kernel configuration tree (symbols map to `drv-*` cargo features); edit with `scripts/menuconfig.sh`, which uses the vendored kconfiglib in `scripts/kconfig/`. |
| [`configs/`](../../configs) | The shipped defconfigs: `x86_64`, `aarch64`, `x86_64_laptop`, `rpi5`, `rpi5_usbroot` (Pi 5 without the SD driver, selected by `RPI5_USBROOT=1`), `raspi4b`, and the `rpi5-batocera` staging profile. The `*.config` files are fragments that `build-all.sh --kconfig <name>` appends, mostly to build one driver or file system as a module (`kvm`, `kvmmod`, `xfsmod`, `f2fsmod`, `fusemod`, `ovlmod`, `wifimod`, ...) or to switch an option on (`nfs`). |
| [`modules/`](../../modules) | Loadable kernel module crates, built by `scripts/kmod/` (`kmod-build.sh`, `kmodpost.py`, `bidcheck.py`). |
| [`scripts/`](../../scripts) | Build, image, run and deploy scripts (`build-all.sh`, `run-qemu.sh`, `mkfs-f2fs-populated.py`, the Raspberry Pi and USB-stick writers, `device-update.sh`, `check-rpi5.sh`, benchmarks). `scripts/lib/` holds the sourced helpers: `alpine-release.sh` (the one place the image's Alpine release is read from `ports/alpine/toolchain.lock`), `cosmic-cache.sh` (the content-keyed binary cache for the COSMIC builds), `netretry.sh` (retrying host-side fetches), `clonecp.sh`, `m6out.sh`, `realpam.sh`. |
| [`artifacts/`](../../artifacts) | Versioned investigation instruments (session drivers, capture harnesses), design notes, and in `artifacts/notes/` the notes that the code or the handbook names. Older lane notes are in the git history only; the history of design decisions and the roadmap is kept outside this repository. Authored sources only; large binaries live outside the repository. |
| [`.claude/skills/run-leandros/`](../../.claude/skills/run-leandros) | The scriptable QEMU driver (`driver.py`) and the test and session runners built on it. See [workflow](../development/workflow.md). |
| [`scripts/toolchain/`](../../scripts/toolchain) | The clang/lld musl cross toolchain: static `<arch>-linux-musl-{cc,c++}` wrappers, `mk-sysroot.sh`/`ensure.sh` over the locked Alpine sysroot (`ports/alpine/toolchain.lock`), `dyn/` for the dynamic COSMIC toolchain. |
| [`linkers/`](../../linkers) | Kernel linker scripts: Limine and direct-boot variants per architecture, and `hot-order.txt`, the fixed order of the kernel's hot functions. |
| [`targets/`](../../targets) | Custom target specs: `*-unknown-kernel.json` for the kernel, `x86_64-unknown-leandros.json` for the hard-float leandros-libc (DOOM). |
| [`limine/`](../../limine) | `limine.conf` copied into the boot image. |
| [`docs/`](../README.md) | This handbook and the historic [design records](../design/README.md). |
| [Project board](https://github.com/users/forain/projects/1) | The live tracker of open work (not a file in the tree). |

Build outputs land in the repository root and are gitignored: `leandros-limine-<arch>.img` (the boot image), `f2fs-data0-<arch>.img` (the populated root volume) and `f2fs-data1-<arch>.img` (the persistent `/home` volume, kept across builds), `initrd-<arch>.cpio[.gz]`, and `target/final-<arch>/` (kernel ELFs and direct-boot binaries).

## Sibling repositories

Large dependencies live outside this tree, as siblings of the repository root (`../<name>`), and are compiled by [`scripts/build-all.sh`](../../scripts/build-all.sh). A missing sibling is skipped with a warning, except where noted.

| Path | Purpose |
|---|---|
| `../brush` | The `brush` shell. Must be the pinned revision plus `ports/brush/patches` — `ports/brush/sync.sh apply ../brush` sets it up; the build refuses an off-pin checkout unless `LEANDROS_BRUSH_UNCHECKED=1`. Path overridable with `LEANDROS_BRUSH_DIR`. |
| `../crossterm` | The crossterm fork brush builds against through `[patch.crates-io]` |
| `../coreutils` | uutils coreutils |
| `../cosmic-epoch` | COSMIC desktop sources, needed only for `LEANDROS_COSMIC_FROM_SOURCE=1` (a normal build takes COSMIC and its portal from packages) |
| `../doomgeneric` | DOOM port; also triggers the SoundFont download |
| `../bottom-leandros` | The `bottom` process monitor |
| `../mame` | Optional: only its `roms/` directory is read, for one game in the image (or `$LEANDROS_MAME_DIR`); MAME itself is a package |
| `../disks-rs` | AerynOS's disk provisioning crates (`disktester`), built unmodified |

The image builder also reads prebuilt staging trees (the COSMIC session binaries, the Mesa GPU stack, D-Bus session payloads, wallpaper and icon data) from an out-of-tree directory, `~/code/leandros-artifacts` (`LEANDROS_ARTIFACTS`; parts of [`scripts/mkfs-f2fs-populated.py`](../../scripts/mkfs-f2fs-populated.py) use the default path whatever the variable says). It is hand-synced per machine and is a known source of machine-to-machine differences; see [workflow](../development/workflow.md#build-outputs-and-image-provenance).

Development worktrees must themselves be siblings of the repository root (`../leandros-slotN`), never nested inside it, because the build resolves these paths relative to the tree ([workflow](../development/workflow.md)).

## See also

- [Prerequisites](../getting-started/prerequisites.md) — what to install before building.
- [Building](../getting-started/building.md) — what `build-all.sh` does with all of the above.
