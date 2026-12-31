# The LeandrOS Handbook

LeandrOS is a `no_std` microkernel written in Rust for **x86-64** and **AArch64**, with a Linux-compatible syscall personality that runs unmodified `*-unknown-linux-musl` software, up to a full COSMIC Wayland desktop. This handbook describes how each part of the system works, how to use it, and why it was built that way. Every page describes the code as it is now; what happened when is on the [history](overview/history.md) page.

New here? Read [Overview](overview/README.md), then [Getting started](getting-started/README.md).

## Contents

### 1. [Overview](overview/README.md)
- [What LeandrOS is](overview/README.md): current state and architecture at a glance
- [Design principles](overview/design-principles.md): the rules every subsystem follows
- [Workspace layout](overview/workspace-layout.md): crates, directories and sibling repositories
- [History](overview/history.md): the milestones, newest first
- [Release notes](overview/release-notes.md): changes that can need an action on an updated system

### 2. [Getting started](getting-started/README.md)
- [Prerequisites](getting-started/prerequisites.md): toolchain, QEMU, linker, sibling repositories, what a public checkout can build
- [Building](getting-started/building.md): `build-all.sh`, its steps, variables and guards
- [Running in QEMU](getting-started/running.md): boot modes, accelerators, disks, networking, GPU modes
- [Logging in](getting-started/logging-in.md): graphical and serial login, accounts

### 3. [Kernel](kernel/README.md)
- [Boot](kernel/boot.md): Limine and DTB boot paths, hand-off to init, the table of all kernel command-line options
- [Memory management](kernel/memory.md): buddy, slab, address spaces, demand paging, the page cache, W^X, reserve and OOM, shrinkers
- [Scheduler and SMP](kernel/scheduler.md): run queues, context switch, CPU bring-up, watchdog
- [IPC](kernel/ipc.md): ports, messages, service discovery
- [System V IPC](kernel/sysvipc.md): shared memory segments, semaphores, message queues
- [System calls](kernel/syscalls.md): the Linux personality, numbers, private calls, AIO and io_uring
- [Processes](kernel/processes.md): thread groups, `fork`, `execve`, the ELF loader, credentials
- [Threads and futexes](kernel/threads-and-futex.md): `clone(CLONE_VM)`, `futex`, robust lists
- [Signals](kernel/signals.md): delivery, frames, `sigaltstack`, job-control stops
- [Time and timers](kernel/time.md): clocks, POSIX timers, `timerfd`, sleeping, the vDSO
- [The event loop](kernel/event-loop.md): `poll`, `select`, `epoll`, wait channels
- [Namespaces, capabilities and sandboxing](kernel/namespaces.md): user, PID, mount and network namespaces, seccomp, Landlock, cgroup v2
- [Loadable kernel modules](kernel/modules.md): Kconfig y/m/n, the module ABI, autoload, the modprobe helper
- [KVM](kernel/kvm.md): `/dev/kvm` on AArch64 (VHE) and AMD SVM hosts
- [I2C and SMBus](kernel/i2c.md): the adapter core, `/dev/i2c-N`, the i801 host
- [x86-64](kernel/arch-x86_64.md) and [AArch64](kernel/arch-aarch64.md): architecture support
- [Kernel invariants](kernel/invariants.md): the hard rules, and the bugs that taught them

### 4. [Servers](servers/README.md)
- [VFS](servers/vfs.md): descriptors, path resolution, mounts, tmpfs, `/proc`, `/sys`, `/dev`, special files
- [fscore](servers/fscore.md): the layer every file system shares (walk, caches, page cache, mount API, modules)
- [Filesystems](servers/filesystems.md): the list of file systems; FAT and exFAT, ext2/3/4, xfs, overlayfs, FUSE, xattrs and ACLs, file handles
- [F2FS](servers/f2fs.md): the root file system: options, Linux compatibility, durability, slow media, knobs
- [NFS client](servers/nfs.md): NFS 4.2 mounts (off by default)
- [Block devices](servers/block-devices.md): disks, partitions, loop devices, discard, `/dev/root`, USB and SD storage
- [Networking](servers/networking.md): TCP/IP and IPv6, AF_UNIX, packet and netlink sockets, virtual links, nftables
- [Network control](servers/netctl.md): the `/dev/netctl` protocol for Wi-Fi and interfaces
- [Bluetooth](servers/bluetooth.md): `/dev/hci0`, the `btd` daemon, HID devices
- [TTYs and virtual terminals](servers/tty-and-vt.md): line discipline, job control, PTYs, VT switching
- [Users and security](servers/security.md): accounts, login, permission enforcement

### 5. Devices and media
- [Graphics](graphics/README.md): the stack and the GPU-only policy
  - [DRM/KMS](graphics/drm-kms.md): the kernel interface Mesa and compositors use
  - [virtio-gpu](graphics/virtio-gpu.md), [Vulkan through Venus](graphics/vulkan-venus.md), [Zink and virgl](graphics/zink-and-virgl.md): graphics in a virtual machine
  - [Mesa](graphics/mesa.md): the packages, their patches and driconf
  - [i915 display](graphics/i915-kms.md): the Intel laptop's display driver
  - [Pi 5 display and V3D](graphics/pi-kms.md): `pi.kms`, the V3D kernel rules
  - [V4L2 and HEVC](graphics/v4l2-hevc.md): video decoding on the Pi 5
  - [Framebuffer console](graphics/console.md): the kernel's own console
- [Audio](audio.md): virtio-snd, Intel HD Audio, the PipeWire server, `aplay`
- [Input](input.md): evdev, keyboards, touchpads, uinput, libinput and the seat

### 6. [Desktop](desktop/README.md)
- [Graphical login](desktop/login.md): greetd, cosmic-greeter, Linux-PAM
- [The COSMIC session](desktop/session.md): cosmic-session, D-Bus, panel and applets, power
- [Flatpak and PackageKit](desktop/flatpak.md): Flathub applications and the apk-backed store
- [Limitations](desktop/limitations.md): what the desktop cannot do yet

### 7. [Userland](userland/README.md)
- [C libraries](userland/libc.md): leandros-libc and musl
- [Programs](userland/programs.md): init, service supervision, sshd, login, shells, utilities
- [Containers](userland/containers.md): podman, crun and pasta
- [Installer](userland/installer.md): `leandros-install` and the installer GUI, dual boot
- [Ports](userland/ports.md): third-party software and how it is built

### 8. [Hardware](hardware/README.md)
- [Virtual machines](hardware/virtual-machines.md): QEMU with HVF, KVM or TCG, UTM
- [Raspberry Pi 5](hardware/raspberry-pi-5.md): building, SD card, boot, the board's drivers
- [Laptop](hardware/laptop.md): the HP EliteBook 840 G5
- [PC hardware](hardware/pc.md): USB boot, NVIDIA, AMD desktop, network cards
- [AWS EC2](hardware/aws-ec2.md): image and AMI tooling, ENA, first boot
- [Drivers](hardware/drivers.md): PCI, virtio, NVMe, USB, Wi-Fi, sensors and thermal

### 9. [Development](development/README.md)
- [Workflow](development/workflow.md): machines, work lanes, FleetCI, the QEMU tools
- [Conventions](development/conventions.md): project rules for code, tests and commits
- [Testing](development/testing.md): the runner, regression suites and how to trust them
- [Debugging](development/debugging.md): watchdog lines, task dumps, the lock checker, counters
- [Profiling](development/profiling.md): `pcsample` and `pcprof`
- [Remote machines](development/remote.md): SSH to real machines, trial kernels, `netwatch=`
- [perfab](development/perfab.md): LeandrOS against Linux on the same machine
- [Performance notes](development/perf/README.md): how to measure, and the latest numbers
  - [file systems](development/perf/fs-baseline.md), [fast stat and open](development/perf/vfast.md), [process start](development/perf/forkexec.md), [mapped-file faults](development/perf/mmapfault.md), [cross-L3 effects](development/perf/xl3.md)
- [farmvm](development/farmvm.md): a large guest that runs tests itself
- [Self-hosting](development/selfhost.md): building the kernel inside a LeandrOS guest
- [Methodology](development/methodology.md): measuring at the destination, refuted premises
- [Known limits](development/known-limits.md): limits by design and answered questions

### Appendix
- [Design records](design/README.md): why some parts are built the way they are
  - [ELF loader](design/k3-elf-design.md), [swap (not built)](design/swap.md), [sshd privilege separation](design/sshd-privsep.md), [MediaTek Bluetooth set-up](design/btmtk-wmt-sequence.md)
  - fscore: [`Serve`](design/fscore-serve.md), [mount API](design/fscore-mount.md), [file data](design/fscore-filemap.md), [memfs](design/fscore-memfs.md), [synthetic trees](design/fscore-synth.md), [procfs](design/fscore-procfs.md)
  - file systems: [module ABI](design/fs-module-abi.md), [range operations](design/fs-range-ops.md), [devtmpfs](design/devtmpfs.md), [overlayfs](design/overlay.md)
- [Project board](https://github.com/users/forain/projects/1): open work
- License: GPL-3.0 ([`LICENSE`](../LICENSE))
