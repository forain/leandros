# The LeandrOS Handbook

LeandrOS is a `no_std` microkernel written in Rust for **x86-64** and **AArch64**, with a Linux-compatible syscall personality that runs unmodified `*-unknown-linux-musl` software — up to a full COSMIC Wayland desktop. This handbook describes how each part of the kernel and the operating system works and, above all, **why it was designed that way**.

New here? Read [Overview](overview/README.md), then [Getting started](getting-started/README.md).

## Contents

### 1. [Overview](overview/README.md)
- [What LeandrOS is](overview/README.md) — current state and architecture at a glance
- [Design principles](overview/design-principles.md) — the cross-cutting rules every subsystem follows
- [Workspace layout](overview/workspace-layout.md) — crates, directories, and sibling repositories
- [History](overview/history.md) — milestone timeline
- [Release notes](overview/release-notes.md) — changes that can need an action on an updated system

### 2. [Getting started](getting-started/README.md)
- [Prerequisites](getting-started/prerequisites.md) — toolchain, QEMU, linker, sibling repos, musl cross toolchain
- [Building](getting-started/building.md) — `build-all.sh`, release-only builds
- [Running in QEMU](getting-started/running.md) — boot modes, accelerators, disks, networking, GPU modes
- [Logging in](getting-started/logging-in.md) — graphical and serial login, accounts

### 3. [Kernel](kernel/README.md)
- [Boot](kernel/boot.md) — Limine and DTB boot paths, hand-off to init
- [Memory management](kernel/memory.md) — buddy, slab, VMM, demand paging, CoW, the unified page cache, W^X, user-copy discipline
- [Scheduler and SMP](kernel/scheduler.md) — run queues, context switch, CPU bring-up, watchdog
- [IPC](kernel/ipc.md) — ports, messages, `sys_call`, auxv service discovery
- [System V IPC](kernel/sysvipc.md) — shared memory segments, semaphores, message queues
- [System calls](kernel/syscalls.md) — the native ABI and the Linux personality
- [Processes](kernel/processes.md) — thread groups, `fork`/`execve`, the ELF loader, credentials
- [Threads and futexes](kernel/threads-and-futex.md) — `clone(CLONE_VM)`, `futex`, the pthreads split
- [Signals](kernel/signals.md) — delivery, frames, `sigaltstack`, job-control stops
- [Time and timers](kernel/time.md) — the monotonic clock, POSIX timers, `timerfd`, sleeping
- [The event loop](kernel/event-loop.md) — `poll`/`select`/`epoll`, wait channels, readiness edges
- [Namespaces, capabilities and sandboxing](kernel/namespaces.md) — user/PID/mount/network namespaces, id maps, seccomp, cgroup v2
- [Loadable kernel modules](kernel/modules.md) — Kconfig Y/M/N, module slots, the kapi table, autoload, root on a module
- [KVM](kernel/kvm.md) — `/dev/kvm` on AArch64 (VHE) and AMD SVM hosts
- [I2C and SMBus](kernel/i2c.md) — the adapter core, `/dev/i2c-N`, the i801 host
- [x86-64](kernel/arch-x86_64.md) and [AArch64](kernel/arch-aarch64.md) architecture support
- [Kernel invariants](kernel/invariants.md) — the hard rules, and the bugs that taught them

### 4. [Servers](servers/README.md)
- [VFS](servers/vfs.md) — fd tables, mounts, tmpfs, shared memory, `/proc`, `/sys`
- [fscore](servers/fscore.md) — the shared file-system layer (`Serve`, caches, mount API, synthetic `/proc` and `/sys`, shrinkers)
- [Filesystems and storage](servers/filesystems.md) — xfs, FAT and exFAT, overlayfs, `/dev` on memfs, F2FS (including performance on slow media and the storage knob table), xattrs and POSIX ACLs, block devices
- [Networking](servers/networking.md) — smoltcp TCP/IP and IPv6, nftables and a complete AF_UNIX
- [TTYs and virtual terminals](servers/tty-and-vt.md) — line discipline, job control, PTYs, VT switching
- [Network control](servers/netctl.md) — the `/dev/netctl` protocol
- [Bluetooth](servers/bluetooth.md) — the `/dev/hci0` host seam and `btd.sock`
- [Users and security](servers/security.md) — accounts, login, permission enforcement

### 5. Devices and media
- [Graphics](graphics/README.md) — [DRM/KMS](graphics/drm-kms.md), [virtio-gpu](graphics/virtio-gpu.md), [console](graphics/console.md), [Vulkan via Venus](graphics/vulkan-venus.md), [Zink and virgl](graphics/zink-and-virgl.md), [Mesa](graphics/mesa.md), [Pi 5 display and V3D](graphics/pi-kms.md), [V4L2 and HEVC](graphics/v4l2-hevc.md)
- [Audio](audio.md) — virtio-snd, Intel HD Audio, the PipeWire server, `aplay`
- [Input](input.md) — evdev, virtio-input, libinput and the seat/udev shims

### 6. [Desktop](desktop/README.md)
- [Graphical login](desktop/login.md) — greetd, cosmic-greeter, real Linux-PAM
- [The COSMIC session](desktop/session.md) — cosmic-session, D-Bus, panel and applets
- [Flatpak, PackageKit and service activation](desktop/flatpak.md) — libflatpak, the apk-backed PackageKit facade, busd activation
- [Limitations](desktop/limitations.md) — what the desktop still cannot do

### 7. [Userland](userland/README.md)
- [C libraries](userland/libc.md) — leandros-libc, musl
- [Programs](userland/programs.md) — init, login, shells, utilities
- [Containers](userland/containers.md) — podman, crun, pasta on the namespace stack
- [Installer](userland/installer.md) — `leandros-install` and the installer GUI: layout, account setup, dual boot
- [Ports](userland/ports.md) — third-party software and how it is built

### 8. [Hardware](hardware/README.md)
- [Virtual machines](hardware/virtual-machines.md) — QEMU, HVF/KVM/TCG, UTM
- [Raspberry Pi 5](hardware/raspberry-pi-5.md) — building, SD card preparation, bring-up
- [Laptop](hardware/laptop.md) — the EliteBook 840 G5
- [PC hardware](hardware/pc.md) — USB boot, USB input, NVIDIA, r8169, HD Audio, storage on a slow stick
- [AWS EC2](hardware/aws-ec2.md) — image and AMI tooling, ENA, IMDS first boot
- [Drivers](hardware/drivers.md) — PCI, virtio, SDHCI, USB, Wi-Fi

### 9. [Development](development/README.md)
- [Workflow](development/workflow.md) — machines, work lanes, FleetCI, the QEMU driver
- [Testing](development/testing.md) — regression suites and how to trust them
- [Remote machines](development/remote.md) — SSH to the laptop/PC, trial kernels, `netwatch=`
- [Debugging](development/debugging.md) — watchdog lines, task dumps, capture pitfalls
- [Profiling](development/profiling.md) — `pcsample` and `pcprof`
- [perfab](development/perfab.md) — LeandrOS against Linux on the same machine; [performance notes](development/README.md#pages)
- [farmvm](development/farmvm.md) — a large guest that runs tests itself
- [Self-hosting](development/selfhost.md) — building the kernel inside a LeandrOS guest
- [Methodology](development/methodology.md) — measuring at the destination, refuted premises
- [Conventions](development/conventions.md) — project rules for code and commits

### Appendix
- [Design records](design/README.md) — the original design documents, each with a note on what was built
- [Project board](https://github.com/users/forain/projects/1) — the live work tracker (Todo / In Progress / Done); [development/known-limits.md](development/known-limits.md) — by-design limits and decisions
- License: GPL-3.0 ([`LICENSE`](../LICENSE))
