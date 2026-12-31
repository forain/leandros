# What LeandrOS is

LeandrOS is a `no_std`, bare-metal microkernel written in Rust for **x86-64** (UEFI, QEMU q35, real PCs) and **AArch64** (QEMU `virt`, Raspberry Pi 5). On top of a small microkernel core it implements the **Linux syscall ABI**, so unmodified `*-unknown-linux-musl` binaries — a shell, coreutils, Mesa, a Wayland compositor, the COSMIC desktop, Firefox — run without a source patch or a shim ABI.

## Overview

The kernel core provides scheduling, IPC and memory management. Everything else — the VFS, file systems, the DRM/KMS graphics stack, audio, input, terminals, networking — is structured as **servers**: separate crates that own their state and are reached through typed IPC ports. A **Linux-compatible syscall personality** sits in front of all of it: the dispatcher implements the real Linux syscall numbers for each architecture and routes each call to the core or to the server that owns the resource.

The goal is that a Linux program cannot tell the difference. When LeandrOS and Linux disagree, LeandrOS is wrong, and the fix belongs in the kernel, not in the program (see [design principles](design-principles.md)).

## Current state (December 2026)

- **Graphical login by default, on both architectures.** PID 1 (`userland/init`) supervises `greetd` + `cosmic-greeter` on the display, a serial `login:` getty, and text logins on virtual terminals 2–6. The greeter runs unprivileged (uid 990), authenticates against `/etc/shadow` (`root`/`root` or `leandro`/`leandro`) and hands off to a full **COSMIC desktop** with panel, dock, applets, `cosmic-term`, Settings, D-Bus activation and an xdg-desktop-portal. See [Logging in](../getting-started/logging-in.md) and [the desktop stack](../desktop/README.md).
- **COSMIC comes from Alpine packages** and is unmodified apart from four patches for bugs that exist on Linux too: three to `cosmic-comp` (`ports/cosmic-comp/`) and one to `cosmic-idle` (`ports/cosmic-idle/`). The `cosmic-comp` package also carries patches that lower the cost of a frame on the Raspberry Pi 5 ([Pi KMS](../graphics/pi-kms.md#what-a-cosmic-frame-costs)). Every incompatibility with LeandrOS was fixed on the kernel side.
- **COSMIC renders on the host GPU only**: Venus (Vulkan) with Zink where the host supports it, virgl (OpenGL passthrough) otherwise. A guest without a hardware renderer does not start the graphical login; software rendering is an opt-in for debugging. See [Running](../getting-started/running.md#gpu-paths) and [graphics](../graphics/README.md).
- **Software**: the `brush` shell, uutils coreutils, Mesa, PipeWire/WirePlumber, Firefox, DOOM, MAME, `disks-rs`, `podman` (root and rootless, bridge and `pasta` networking), Flatpak with `cosmic-store`, a PackageKit facade over `apk`, and the real Linux-PAM behind `sudo`, `su` and `greetd`. Most of it is installed from Alpine packages: the image tracks Alpine's rolling `edge`, `ports/alpine/*.lock` pins exactly what was resolved, and packages with LeandrOS patches come from a public signed APK repository. See [ports](../userland/ports.md).
- **Real hardware**: an x86-64 PC boots from a USB stick, with NVIDIA's open GPU kernel modules driving an RTX 3070. An HP EliteBook (all Intel) runs COSMIC on i915 with Wi-Fi, touchpad, webcam, external displays, battery, backlight, Bluetooth and microphone. The Raspberry Pi 5 has Wi-Fi, Ethernet, USB, Bluetooth, HDMI audio, SD storage and a V3D GPU driver that Mesa renders the desktop on. See [hardware](../hardware/README.md).
- **File systems**: F2FS is the root. xfs, ext2/3/4, FAT12/16/32 and exFAT mount from block devices, read-only unless the kernel command line allows writing (`xfs.rw=1`, `ext4.rw=1`, `fat.rw=1`). An NFS 4.2 client exists behind `CONFIG_NFS_FS` (off by default). tmpfs, `/dev`, `/proc`, `/sys`, FUSE and overlayfs share one layer, [fscore](../servers/fscore.md). See [file systems](../servers/filesystems.md).
- **Loadable kernel modules**: drivers are configured Y/M/N with `scripts/menuconfig.sh`; network, block, sound, USB, Wi-Fi, Bluetooth, GPU and sensor drivers, KVM and the file systems f2fs, xfs, ext4, FAT, FUSE and overlay build as modules loaded by alias. See [kernel modules](../kernel/modules.md).
- **KVM**: `/dev/kvm` runs unmodified QEMU `-accel kvm` guests on AMD SVM hosts (in the x86-64 default config) and on aarch64 kernels built with `CONFIG_KVM=y` (default off there). See [KVM](../kernel/kvm.md).
- **kexec**: a running LeandrOS boots another kernel image, on both architectures and on the real laptop and Pi; this is also how `scripts/device-update.sh` tries a new kernel on a device and keeps it only if every check passed ([remote](../development/remote.md)).
- **Installer**: `leandros-install` and a COSMIC GUI install to an internal disk, alone or beside another OS, and set up the account, time zone and keyboard ([installer](../userland/installer.md)).
- **Networking and Wi-Fi**: IPv4 and IPv6 per interface, bridges, NAT and `nf_tables` for containers; WPA2-PSK and WPA3-Personal (SAE) on the laptop's Intel chip and the Pi 5's Broadcom chip ([networking](../servers/networking.md), [netctl](../servers/netctl.md)).
- **Bluetooth**: `btd` and `bthid` in userland over a raw HCI node, with an `org.bluez` shim for the COSMIC Bluetooth applet.
- **Power and sensors**: thermal zones and hwmon chips in `/sys/class`, an orderly power-off at a critical temperature or at 5 % battery, and CPU idle states ([modules](../kernel/modules.md#6-which-drivers-are-modules), [scheduler](../kernel/scheduler.md#idle-states)).
- **Toolchain**: all host-side C and C++ builds with clang and lld against a locked Alpine musl sysroot, the same musl the image ships ([prerequisites](../getting-started/prerequisites.md#the-clanglld-musl-cross-toolchain)). The build works on macOS and on Linux.
- **Testing**: FleetCI, the test farm, runs the full regression on both architectures and tests branches together in a merge queue before `main` moves ([workflow](../development/workflow.md), [testing](../development/testing.md)).

The dated record of how it got here is in [History](history.md); the live list of open work is the [project board](https://github.com/users/forain/projects/1).

## Architecture at a glance

```
┌──────────────────────────────────────────────────────────────┐
│                  User space (EL0 / Ring 3)                   │
│  ┌──────────┐  ┌──────────┐  ┌──────────┐  ┌──────────┐      │
│  │  COSMIC  │  │  brush   │  │ Firefox  │  │  aplay,  │      │
│  │ desktop  │  │  shell   │  │  DOOM …  │  │ tests …  │      │
│  └────┬─────┘  └────┬─────┘  └────┬─────┘  └────┬─────┘      │
│  ┌────┴─────────────┴─────────────┴─────────────┴─────┐      │
│  │ Mesa (Zink/Venus, virgl) · libinput · musl  │      │
│  └────────────────────────┬───────────────────────────┘      │
├───────────────────────────┼──────────────────────────────────┤
│                     Linux syscall ABI                        │
├───────────────────────────┼──────────────────────────────────┤
│                 Kernel (EL1 / Ring 0)                        │
│  ┌────────────────────────┴───────────────────────────┐      │
│  │ syscall personality: Linux numbers, path resolver, │      │
│  │ fd tables, signals, futexes, poll/epoll            │      │
│  └───────┬──────────────────────────────────┬─────────┘      │
│          │ IPC ports (send / recv / call)   │                │
│  ┌───────┴──────────────────────────────────┴─────────┐      │
│  │ Servers: VFS · fscore (f2fs, tmpfs, /proc, /sys,   │      │
│  │ xfs, ext4, FAT, FUSE, overlay) · xattr/ACL · DRM · │      │
│  │ PipeWire · evdev · tty/VT/PTY · net (IP, AF_UNIX)  │      │
│  └───────┬──────────────────────────────────┬─────────┘      │
│  ┌───────┴───────┐ ┌──────────────┐ ┌───────┴────────┐       │
│  │ scheduler,    │ │ IPC ports,   │ │ MM: buddy,     │       │
│  │ SMP, ELF exec │ │ messages     │ │ slab, VMM, CoW │       │
│  └───────────────┘ └──────────────┘ └────────────────┘       │
│  ┌───────────────┐ ┌──────────────┐ ┌────────────────┐       │
│  │ boot: Limine, │ │ drivers:     │ │ arch: x86_64 / │       │
│  │ DTB, direct   │ │ virtio, PCI, │ │ aarch64 traps, │       │
│  │               │ │ USB, SDHCI…  │ │ IRQs, timers   │       │
│  └───────────────┘ └──────────────┘ └────────────────┘       │
└──────────────────────────────────────────────────────────────┘
```

**IPC model.** Components communicate through *ports* (bounded message queues). The kernel exposes three primitives: `send` (non-blocking enqueue), `recv` (blocking dequeue on an owned port) and `call` (send, then block on a private reply port). There is no shared memory between tasks unless it is explicitly mapped. Server port ids are stamped into each process's ELF auxiliary vector, so a client finds its servers in O(1) without a name service. Details: [IPC](../kernel/ipc.md).

**Where the servers run.** The server crates (`servers/*`) are linked into the kernel image and registered at boot by [`kernel/src/init.rs`](../../kernel/src/init.rs) ("in-kernel servers"); a port can carry a *direct handler* that the IPC layer calls synchronously in the caller's context ([`ipc/src/port.rs`](../../ipc/src/port.rs)). The microkernel split is therefore today a **structural** boundary — separate crates, private state, a message interface — rather than a privilege boundary. The consequence shows up throughout the handbook: server code runs at kernel privilege and must follow the kernel's rules, for example never touching user memory while holding a scheduler lock ([kernel invariants](../kernel/invariants.md)). See [the server layer](../servers/README.md).

## In this section

- [Design principles](design-principles.md) — the cross-cutting rules every subsystem follows, and why.
- [Workspace layout](workspace-layout.md) — crates, directories and the sibling repositories the build uses.
- [History](history.md) — a dated milestone timeline with commit ids.
- [Release notes](release-notes.md) — changes that can need an action on an updated system.

## See also

- [Getting started](../getting-started/README.md) — build and boot it.
- [Kernel](../kernel/README.md), [servers](../servers/README.md), [graphics](../graphics/README.md), [desktop](../desktop/README.md).
- [Development](../development/README.md) — workflow, testing, debugging.
