# Real PCs (x86_64 UEFI)

A real x86_64 PC boots LeandrOS from a USB stick: the UEFI firmware loads Limine from the stick, the
kernel finds its F2FS root on the same stick through its own xHCI and USB storage drivers, and a USB
keyboard logs in. On the test desktop with an NVIDIA RTX 3070, the COSMIC desktop and Firefox run on the
GPU, with network over a Realtek card and sound over Intel HD Audio. This page covers the stick, the USB
stack, the kernel log on the stick, power and suspend, the NVIDIA driver and the Realtek driver. The
all-Intel laptop has its own page, [laptop.md](laptop.md).

## Status

| Capability | State |
|---|---|
| UEFI boot from a USB stick, F2FS root and `/home` on the stick | Works |
| USB keyboards and mice, hubs, hot-plug, ejecting disks | Work |
| Kernel log kept on the stick | Works (last four boots) |
| All CPUs, also with sparse APIC IDs | Works |
| `poweroff`, `reboot` through ACPI | Work |
| Suspend to RAM (S3) | Works in QEMU; does not resume on the laptop |
| NVIDIA RTX 3070 | Works: GSP firmware boot, Vulkan (Mesa NVK), OpenGL (Zink), KMS, COSMIC, Firefox with video and sound. As a loadable module it is tested only in QEMU |
| Realtek RTL8111/8168 Ethernet | Works. RTL8125B (2.5G) is written and not yet tried on hardware |
| Intel HD Audio | Works ([audio.md](../audio.md)) |
| Wi-Fi | None on the desktop; Intel 8265 on the laptop |
| AMD Ryzen 7000 desktop | Boots; the integrated GPU has no driver ([below](#amd-zen-4-desktop)) |

The test desktop is an Intel Kaby Lake machine (four cores, APIC IDs 0, 2, 4, 6) with a Realtek RTL8111
network card and an ASUS RTX 3070 (`10de:2484`).

## Booting from a USB stick

### Writing the stick

```sh
./scripts/build-all.sh                                  # release, both architectures
./scripts/write-usb.sh x86_64 /dev/sdX                  # Linux; see lsblk
./scripts/write-usb.sh x86_64 /dev/diskN --gpt          # macOS; GPT instead of MBR
./scripts/write-usb.sh aarch64 --image stick.img        # a raw image instead of a device
```

`write-usb.sh` writes Limine (UEFI, and the BIOS stage on x86_64), the kernel, the initrd, the F2FS
root and a persistent F2FS `/home`:

| Partition | MBR (default) | GPT (`--gpt`) |
|---|---|---|
| 1 | 512 MiB FAT32 ESP, type `0xEF`, active | 512 MiB EFI System partition |
| 2 | F2FS root, type `0x83` | F2FS root |
| home | F2FS, label `leandros-home` | F2FS, named `LEANDROS home` |
| log | 64 MiB raw, type `0xDA` | 64 MiB raw, named `LEANDROS-LOG` |
| x86_64 only | | A 1 MiB BIOS boot partition, listed last (Limine's BIOS installer needs it) |

| Option or variable | Meaning |
|---|---|
| `--yes` | Skip the confirmation |
| `--gpt` | GPT instead of MBR |
| `--no-cmdline` | Do not write `root=PARTUUID=...` into the stick's `limine.conf`; the kernel then chooses the root itself |
| `--reset-home` | Write a fresh `/home` even when the stick has one that could be kept |
| `--full` | Write every block. The default writes only blocks that hold data (see below) |
| `--sparse` | With `--image`: write onto an existing image instead of replacing it |
| `--authorized-keys F`, `--no-keys` | Put SSH public keys on the ESP; `espctl boot` merges them into root's `authorized_keys` at every boot. Default: `~/.ssh/leandros_remote.pub` if it exists |
| `LEANDROS_USB_EXTRA_CMDLINE` | Further kernel arguments |
| `LEANDROS_USB_ROOT_GIB` | Space reserved for the root partition (default 16, at most half the stick) |
| `LEANDROS_USB_HOME_GIB` | With `--image`: size of the home partition (default 8) |

**`/home` is kept.** The home partition takes the rest of the stick. The root partition is reserved
larger than the root image so that the home partition stays in place from build to build. When the
stick already has a `leandros-home` volume exactly where the new layout puts it, it is reused and not
written. A home partition somewhere else stops the script; `--reset-home` replaces it. With less than
256 MiB left there is no home partition.

**Sparse writing.** Cheap flash treats every block ever written as in use, so writing the zeros of a
mostly empty image makes later writes slow. `scripts/sparse-write.py` writes only blocks that hold data
and the few that must be written even when zero (partition tables, FAT structures, F2FS metadata, log
headers).

For an image with the Intel graphics flavour, the script adds the options that start the Intel GPU and
Wi-Fi drivers (`i915.uapi=1 i915.exec=1 i915.kms=1 iwlwifi.start=1 iwlwifi.mgr=1`).

Use `write-usb.sh` only. `scripts/write-usb-x86_64.sh` is a wrapper kept for compatibility, and
`scripts/deploy-x86_64.sh` is an older script that no longer works.

### Choosing the root: `/dev/root`

The kernel resolves `/dev/root` in this order:

1. `root=/dev/<name>` or `root=PARTUUID=...` on the command line. A `root=` that matches nothing gives
   `ENODEV`, a `PARTUUID` that matches twice gives `ENOTUNIQ`; the kernel does not guess.
2. Index 1 of the block registry, if it is a whole virtio disk with an F2FS superblock (the QEMU
   layout).
3. The one removable or `sd*` disk or partition with an F2FS superblock that is not the home volume.
   Ties are broken first by the boot disk (the disk identifier Limine reports), then by partition type.

Nothing found is `ENODEV`. More than one candidate is `ENOTUNIQ`, with a `[BLK]` line that lists them.
Init retries `ENODEV` every 100 ms for 30 s (disks can appear late), and on `ENOTUNIQ` it says what to
do (remove the other disks or set `root=PARTUUID=`) and stops. `root.fail=reboot` restarts instead of
stopping; it is meant for trial boot entries.

The kernel reads the boot disk identifiers from Limine's raw response, because the `limine` crate 0.6.3
declares that structure wrongly.

The block registry and the partition scanner are in [drivers.md](drivers.md#block-devices); the VFS side
is in [servers/block-devices.md](../servers/block-devices.md).

### Testing the stick path in QEMU

```sh
./scripts/run-qemu.sh aarch64 --usb-stick           # MBR stick
./scripts/run-qemu.sh x86_64  --usb-stick=gpt
LEANDROS_USB_IMAGE=s.img ./scripts/run-qemu.sh x86_64 --usb-stick
```

`--usb-stick` (UEFI boots only) builds the stick image when needed and attaches only `qemu-xhci` and
`usb-storage`, with no virtio disks, so the firmware, Limine and the kernel must find everything over
USB as on a PC. The test harness can attach several sticks (`LEANDROS_USB_STICK=a.img,b.img`) and unplug
one. The `regress` suite passes on a USB root.

## The USB stack

The `usb` crate (`drivers/usb`) holds the host controller and class drivers;
`drivers/src/usb_hcd.rs`, `usb_storage.rs` and `usb_hid.rs` connect them to the kernel. Every PCI xHCI
controller is used, on both architectures; without one the cost is one lookup. USB storage, USB HID and
the webcam driver also build as modules ([kernel/modules.md](../kernel/modules.md)).

### xHCI host controller

`drivers/usb/src/xhci/`:

- **Start.** The controller is taken over from the firmware (with a 1 s limit, then by force), stopped
  if it was left running, and reset. Up to 64 device slots. Intel chipset port routing is set as Linux
  does.
- **Polled.** Bulk and control transfers poll for their completion; events are matched to their
  transfer by address, so late events of cancelled transfers are ignored. Every wait has a deadline on
  the monotonic clock.
- **DMA safety.** Only `DmaBuf` memory reaches the controller (aligned, never across a 64 KiB border,
  below 4 GiB for a 32-bit controller); callers' buffers are copied. A transfer that times out is
  stopped at the controller before its buffer is reused. If that fails, only the device's slot is
  disabled; the controller is halted only when that fails too.
- **Transfers.** Bulk transfers of up to 1 MiB (16 chained blocks of 64 KiB). Isochronous IN pipes for
  the webcam.
- **Ports and hubs.** Root ports are debounced for 100 ms. USB 2 and SuperSpeed hubs are supported, and
  a hub and what is behind it is enumerated again after an unplug. A hub behind a hub has not been
  tried on hardware.
- **A controller that disappears** (a Thunderbolt controller that powers down reads all ones) has its
  devices detached once and is left alone; `usb.tbxhci=0` disables that guard.
- The driver object is small by construction (compile-time size checks), because kernel stacks are
  128 KiB and a large value built on the stack overwrites memory silently.

`lsusb` lists devices with role, port and speed, and one root hub per controller. Init prints
`lsusb --summary` above the first login prompt when USB devices exist. Raw access for programs (libusb)
is through usbfs, `/dev/bus/usb/BBB/DDD`, for root only.

### Mass storage: bulk-only transport and SCSI

`drivers/usb/src/msc/` implements the bulk-only transport with its error recovery, and a SCSI disk
layer: `TEST UNIT READY` until the device is ready (10 s at most), `READ CAPACITY(10)` or `(16)`,
write-protect from `MODE SENSE`, `READ`/`WRITE(10)` or `(16)`, sector sizes 512 and 4096. A command is
tried three times, then after a reset three more; an unplugged device is not retried, so its removal is
reported fast.

`drivers/src/usb_storage.rs` registers each unit as a block device `sdX` (removable when the device
says so) and the block layer scans its partitions. Commands carry up to 120 KiB and have a 30 s budget.
The cache is flushed (`SYNCHRONIZE CACHE`) only on a disk that reports a write cache; a stick that
refuses the command counts as write-through. A disk can be ejected and switched off (the `CDROMEJECT` ioctl and what udisks sends); with a mounted
file system that is `EBUSY`. Root can detach a device by writing its `remove` file in
`/sys`.

Not supported: UAS (devices that offer only UAS are skipped).

### Reads before writes, and the slow-stick emulation

On a cheap USB 2.0 stick a small write takes 0.5 to 1.3 s and a read about a millisecond. Writes are
background work (checkpoints, the log); reads are what a person waits for. The disk lock therefore
orders by kind:

- A read queues ahead of every queued write and flush, so it waits for at most the one write that is
  already on the wire. A queued write is overtaken by at most 64 reads.
- A long write gives the disk to waiting reads between its commands.
- Every write registers its block range; a read of the same blocks waits for it.
- A wait for the disk lock of 300 ms or more is logged as `[IOWAIT]`, and a `[usbms]` summary every 5 s
  splits the waits into reads and writes
  ([debugging.md](../development/debugging.md)).

`usbms.wryield=0` turns the ordering off. The driver can imitate such a stick in QEMU:
`usbms.delay_us=N` and `usbms.wdelay_us=N` add time to every read or write command, and
`usbms.au_kib=K usbms.au_open=N usbms.merge_us=M` charge `M` µs for a write outside the `N` most
recently written `K` KiB units. `usbms.delay_us=1500 usbms.au_kib=4096 usbms.au_open=2
usbms.merge_us=1000000` is close to the test PC's stick. All `usbms.*` options are in
[servers/block-devices.md](../servers/block-devices.md#kernel-command-line-knobs), the file system side in
[servers/f2fs.md](../servers/f2fs.md#performance-on-slow-media).

### Keyboards and mice

`drivers/usb/src/hid/` drives boot-protocol keyboards and mice:

- Reports are collected from the timer tick of the boot CPU (100 Hz). The tick only tries the
  controller lock; if a transfer is running, the reports wait for the next tick.
- Keys go to `event0` and the mouse to `event1`, the same evdev nodes as the virtio devices, so the
  console, VT switching and COSMIC need nothing special. Mouse motion is turned into an absolute
  position, one count per pixel, with no acceleration.
- Key repeat follows the console's rate (250 ms, then every 33 ms). The lock LEDs follow the VT, or the
  compositor while it owns the keyboard.
- Only the first boot keyboard interface of a device is used. Devices that speak only the report
  protocol (tablets, media keys, game pads) are listed as unsupported.

In QEMU, `run-qemu.sh <arch> --usb-input[=kbd,mouse,tablet] [--no-i8042]` replaces the virtio input
devices with USB ones.

### The "phantom input" that was not input

Two rules came from a first boot where digits filled the console after `login:` and looked like
keyboard input:

- **The label and the numbers of a diagnostic line take the same console route.** The digits were
  kernel diagnostics whose text went only to the serial port while the numbers also went to the screen.
- **The PS/2 controller is used only when it exists.** The driver trusts the ACPI flag for it, otherwise
  runs the controller self-test, masks its interrupt when absent and accepts only valid bytes. A serial
  port that reads `0xFF` because it is absent counts as "no data".

## The kernel log on the stick

A PC often has no serial port, so the stick carries the kernel log. Every console byte goes into a
2 MiB ring in RAM, and `kernel/src/klog.rs` writes it to the raw log partition of the boot disk, which
it finds by partition type. The partition holds four slots, so the last four boots are kept.

The log is flushed on `sync`, `poweroff`, `reboot`, panic and hung-task reports, and periodically:
every 2 s on fast media, and on slow media so rarely that flushing costs about 2 % of the device's time
(at most every 5 minutes). After a hard hang the end of the log can therefore be minutes old. The
flusher writes without holding a lock and appends its header to the data instead of rewriting a far
block, because that is what slow sticks do badly.

```sh
sudo ./scripts/read-usb-log.sh /dev/sdX > boot.log        # the latest boot
sudo ./scripts/read-usb-log.sh /dev/sdX --all             # every kept boot, oldest first
./scripts/read-usb-log.sh stick.img                       # a QEMU image
```

The script reports on stderr which boot and how many bytes it read, and the flags of the slot: `FULL`
(the slot filled up), `LOST` (the ring overflowed), `PANIC`.

`klog.keep=1` additionally keeps the end of the log in RAM across a reset or panic, and the next boot
prints it. On a running system the log is read with `dmesg`, `/dev/kmsg` and `/proc/kmsg`
([debugging.md](../development/debugging.md)).

## CPUs on real topology

CPUs are numbered densely in the order they come up (`MAX_CPUS` is 64), whatever their APIC IDs. They
are listed from the ACPI MADT and started one at a time. x2APIC mode is used when the firmware hands
over in it or an APIC ID is above 254. The boot log shows the mapping:
`[SMP] 4 CPUs online (xAPIC) cpu:apic 0:0 1:2 2:4 3:6`. See
[kernel/arch-x86_64.md](../kernel/arch-x86_64.md).

## Power

`poweroff` uses ACPI S5 from the tables parsed at boot.

### Warm reboot

`reboot` follows Linux's chain: the ACPI reset register, the keyboard controller, both once more, port
`0xCF9` with `0x06`, then `0x0E` (a cold reset), then a triple fault. Pending ACPI events are cleared
first. The chain is logged as `[REBOOT] chain: ...` before the last log flush.

| Option | Meaning |
|---|---|
| `reboot.method=auto\|acpi\|kbd\|cf9\|cf9full\|triple` | Try this step first |
| `reboot.type=cold` | The same as `reboot.method=cf9full` |
| `panic=<s>` | Restart that many seconds after a panic |

### Suspend

Suspend is built in layers, and everything past the first is behind `pm.s3=1`. **It works end to end in
QEMU. On the laptop the machine did not come back from its one real S3 attempt**, so treat suspend on
hardware as not working.

1. **Device freeze** (`kernel/src/pm.rs`). Drivers are suspended in order (keyboard controller, display,
   network, block layer, NVMe, xHCI, then PCI config space through `drivers/src/pci_pm.rs`) and resumed
   in reverse; a failed suspend resumes what already ran. This is Linux's `pm_test=devices` level and is
   what `echo freeze > /sys/power/state` does.
2. **The sysfs files** `/sys/power/{state,mem_sleep,pm_test,wakeup_count}` and
   `/sys/class/rtc/rtc0/{wakealarm,since_epoch}`. `mem` is `EINVAL` without `pm.s3=1`, and with it needs
   an armed RTC alarm of at most 300 s unless `pm.s3_require_rtc=0`.
3. **The ACPI sleep methods** (`_TTS`, `_PTS`, `_WAK`), run by the AML interpreter.
4. **The S3 path** (`arch/x86_64/src/s3.rs`, `kernel/src/pm_s3.rs`): a real-mode wake stub, CPU and
   interrupt controller state saved and restored. It needs a single online CPU.
5. **xHCI across S3**: the controller state is restored or the controller is reset, and devices keep
   their slots, so a root on a USB stick survives. A disk whose capacity changed is marked gone.

After a resume the virtio devices are set up again, NVMe controllers are reset, and
`CLOCK_BOOTTIME` includes the time asleep. Programs that used a virtio GPU 3D context lose it
(`ECANCELED`).

| Option | Meaning |
|---|---|
| `pm.s3=1` | Allow `mem` |
| `pm.s3_require_rtc=0` | Allow a sleep without an RTC alarm |
| `pm.test=<level>` | Stop at a test level: `freezer`, `devices`, `platform`, `processors`, `core` |
| `pm.s3_dryrun=1\|2` | Run the sleep methods after boot without sleeping |
| `pm.s3_xhci=auto\|restore\|reinit` | How xHCI comes back |
| `pm.s3_beep=1`, `pm.s3_reset_after=<s>`, `pm.amltrace=1`, `pm.aml_smi_drop=<value>` | Diagnostics |

Tests: `suspendtest` (`--sysfs`, `--pci`, `--pci-deep`, `--xhci-halt`, `--s3`), and the suites
`s3guesthost` and `s3guestnvme`.

## NVIDIA RTX 3070

### Why this matters, and the decision

COSMIC renders only on a hardware GPU ([graphics/README.md](../graphics/README.md)). Without a GPU
driver the PC boots to the console and init prints `NO GPU RENDERER`. The driver is built from these
parts:

| Layer | Choice | Why |
|---|---|---|
| Kernel | NVIDIA's **OpenRM** (`open-gpu-kernel-modules`, MIT licence), linked behind a layer of operating system callbacks | RM already knows how to start the GSP firmware of every recent GPU; the Haiku port proved the approach |
| Userspace | Upstream Mesa **NVK** and **Zink**, unmodified | The maintained open Vulkan driver, with GL on top |
| Between them | The **nouveau UAPI**, answered by the DRM server | NVK speaks nouveau's kernel interface; the driver must be named `nouveau`, version 1.3.1 or newer |
| Display | The firmware's framebuffer, updated by copies on the GPU; no mode setting | The firmware has already lit the display |

Alternatives dropped: porting nouveau's GSP code to Rust (kept as the fallback had OpenRM not worked),
and Linux's `nova-core`, which is GPL-2 only.

### Stage G1: a read-only probe

`drivers/src/nvidia_probe.rs` runs at boot when a display device of vendor `10de` exists and logs
`[NVPROBE]` lines: config space, BAR sizes, capabilities, the chip id, the video BIOS, and where the
firmware framebuffer lies in the GPU's BARs. It changes nothing. `nvprobe.off=1` disables it;
`nvprobe.dumpvbios=1` puts the video BIOS into the log.

### Building OpenRM freestanding

`ports/openrm/` pins OpenRM **570.86.16** and the GSP firmware of the same version (RM refuses any
other). Nothing from NVIDIA is in the repository: `fetch.sh` downloads and verifies by SHA-256, and
`build.sh` runs NVIDIA's own Makefile with the kernel's toolchain to produce `libnvrm.a`.

```sh
ports/openrm/fetch.sh                      # source and firmware, verified
./scripts/build-all.sh --nvidia            # libnvrm.a and an x86_64 kernel with the driver
```

The kernel links it through the `nvidia-rm` crate (`drivers/nvidia`), x86_64 only. A default kernel
contains none of it.

### Stage G2: the OS shim and GSP boot

RM needs 344 operating system callbacks. The ones a GPU that only renders ever reaches are implemented
(in Rust, with a small C file); the rest are stubs that log their name and fail. RM asks whether the
caller is an administrator; the answer is the host's `CAP_SYS_ADMIN`, so root inside a container is not
one.

The bring-up runs in an `[nvrm]` kernel thread after init has started, so that the root file system
with the 63 MB firmware (`/lib/firmware/nvidia/570.86.16/gsp_ga10x.bin`) is there. It follows Linux's
probe and start sequence up to `rm_init_adapter`, which loads the firmware and ends with GSP-RM
`INIT_DONE`; that takes about 3.5 s on the RTX 3070. A watchdog thread aborts a step that hangs for
`nvrm.timeout` seconds.

| Option | Meaning |
|---|---|
| `nvrm.start=1` | Full bring-up. Default: detection only |
| `nvrm.stop_after=<step>` | Stop after a named step |
| `nvrm.timeout=<s>`, `nvrm.roottimeout=<s>` | Limit per step (90); wait for the root (180) |
| `nvrm.loglevel=<n>`, `nvrm.reg=Name:val,...` | RM's message level; RM registry overrides |
| `nvrm.nomsi=1` | No MSI |
| `nvrm.nomcfg=1` | Do not give RM the ACPI tables |
| `nvrm.uapi=0`, `nvrm.uapi_log=<n>`, `nvrm.uapi_timeout=<s>` | No nouveau UAPI; its log level; end a channel that makes no progress for this long (10) |
| `nvrm.kms=0`, `nvrm.kms_log=0..2` | No KMS; its log level |
| `nvrm.desktop=0\|1`, `nvrm.vktest=1` | Keep COSMIC off or on; run `/bin/nvk-autotest` at boot (which keeps COSMIC off unless `desktop=1`) |
| `nvrm.conhold=0`, `nvrm.constress=<n>` | See [The console hold](#the-console-hold) |
| `nvrm.selftest=ce\|abi` | The in-kernel self-test (below) |
| `nvrm.testdev=`, `nvrm.fakegpu=`, `nvrm.fakehang=` | Tests in QEMU against the `edu` device |

### G3: an RM client in the kernel

`drivers/nvidia/src/client.rs` is the kernel's own RM client. Every parameter structure it uses is
compared with NVIDIA's headers at run time. `nvrm.selftest=abi` checks the client path in QEMU without
a GPU; `nvrm.selftest=ce` is the hardware test (allocate memory, create a channel, fill and copy with
the copy engine, draw colour bars into the console).

### Stage M5/M6: the nouveau UAPI and NVK

`drivers/nvidia/src/uapi.rs` registers with the DRM server after the bring-up: `card0` and `renderD128`
answer as `nouveau` 1.4.0 with the NVIDIA PCI identity, which makes Mesa choose NVK, and Zink for GL.
Each DRM open is one RM client. Memory, address spaces (`VM_INIT`, `VM_BIND`), channels and command
submission map onto RM objects; fences are read by the DRM sync object layer, which has timeline sync
objects and sync files for this. A watchdog ends channels that hang or report an error. A user's video
memory has a limit. The seam the driver plugs into (`gpu_uapi`) is described in
[graphics/drm-kms.md](../graphics/drm-kms.md).

`nvktest` loads the NVK driver and runs `info`, `fill`, `timeline`, `compute`, `triangle`,
`triangle_depth` and `timestamps`.

### Stage M8: KMS by copy-engine blits

`drivers/nvidia/src/uapi_kms.rs` puts framebuffers on screen through a second seam, `gpu_kms`: the
synthetic connector, CRTC and plane of the DRM server are reused, and a present copies each damaged
rectangle from the client's buffer into the firmware's display surface with the GPU's copy engine. The
surface is checked at boot by reading it back before KMS is offered. While it is active the connector
has one fixed mode, the primary plane accepts linear XRGB and ARGB only, the cursor plane is hidden,
and flip events come at a synthetic 60 Hz. `nvkmstest` is the test.

### OpenGL and the desktop: Zink on NVK

`gpu-env` starts COSMIC on a nouveau `card0` with Zink on NVK. `nvgltest` checks GLES through GBM and
EGL, including the kind of scanout buffer the compositor allocates.

### Waiting for the card

The bring-up takes seconds, so the kernel publishes `/proc/nvrm_state` (`absent`, `probing`, `ready`,
`failed`). `gpu-env` waits up to 90 s while it says `probing`, and init restarts the graphical login
once if the greeter gave up meanwhile.

### The console hold

While RM starts the GSP firmware, the display memory behind the console is being reconfigured, and RM
asks the operating system to stop touching the console. The framebuffer console is therefore held for
that time: output is kept and repainted once at the end. Without the hold, console output in that
window made KMS fail. `nvrm.conhold=0` turns the hold off and `nvrm.constress=<n>` prints `n` lines
inside the window, for tests.

### NVIDIA as a module

`NVIDIA` is a tristate in Kconfig (x86_64 only, `n` in every defconfig). `=y` or `build-all.sh
--nvidia` links OpenRM into the kernel; `=m` builds `nvidia.kmod` (about 10 MiB). The driver reaches the
kernel only through one interface module (`scripts/nvidia/seamcheck.sh` enforces it). `rmmod nvidia`
works until a GPU has registered with DRM; after that the module stays until reboot. The module passes
`nvmodtest` in QEMU and has not been run on the RTX 3070. See
[kernel/modules.md](../kernel/modules.md).

### The NVIDIA test stick

`scripts/nvidia-test-stick.sh <device> [--yes] [--gpt] [--quick] [--cmdline "args"]` (or `--image
<out.img>`) builds `libnvrm.a`, the kernel and the root image with the firmware and tests, and writes a
stick with `write-usb.sh`. Its command line is `nvrm.start=1`, which boots to the graphical login. The
boot self-tests are added with `--cmdline`: `nvrm.vktest=1`, `net.test=1` (`/bin/net-autotest`),
`snd.test=1` (`/bin/snd-autotest`). A later `key=value` replaces an earlier one. `--quick` reuses the
userland of the last build. The script prints the checksum of every firmware file, to compare with the
`[FW]` lines of the boot log.

## Ethernet (Realtek r8169)

`drivers/src/r8169.rs` drives the RTL8111/8168 family (PCI `10ec:8168`, `8161`, `8136`, `8169`, `8167`)
and the RTL8125B (`10ec:8125`; other 8125 revisions and the 8126 are refused). Chip tables and the
interrupt protocol are in `r8169_hw.rs` with host tests in `drivers/r8169-tests`. It also builds as a
module.

- Chips are named by Linux's MAC version numbers, so reports compare with Linux's tables.
- The optional PHY firmware `/lib/firmware/rtl_nic/<chip>.fw` comes from Alpine's
  `linux-firmware-rtl_nic` package.
- Receive is driven by MSI on x86_64 in the way of Linux's NAPI: the interrupt handler masks the chip
  and wakes the network daemon, which drains the ring, unmasks, and looks once more for work that
  arrived meanwhile.
- The link is polled every 250 ms. A transmit that does not complete for 5 s resets the chip. If
  receive stops for 2 s, the driver first acknowledges and re-arms, and resets only if that does not
  help; frames waiting in the ring instead mean that the network daemon is not running, which is logged
  as `RX backlog` and not answered with a reset.
- `[r8169] stats 30 s:` lines and `/proc/net/nic` carry the counters (`irq_recheck_rescued`,
  `rx_desc_unavail_seen`, `rx_stall_recoveries`, `resets`).
- MACVLAN links need `net.rxall=1` (off by default).

| Option | Meaning |
|---|---|
| `r8169.disable=1` | Do not touch the card |
| `r8169.fw=auto\|1\|0` | PHY firmware: load when present (default), wait up to 120 s for the root, or skip |
| `r8169.msi=0` | No interrupts, polling only |
| `r8169.rxirq=0` | Interrupts for link and errors only; receive is polled |
| `r8169.eee=1` | Keep Energy-Efficient Ethernet (default off) |
| `r8169.speed=100` | Advertise 10 and 100 Mbit/s only |
| `r8169.debug=1` | Register dumps at link events |

Not done: checksum and segmentation offload, jumbo frames, legacy interrupts on x86_64 (the driver
polls there without MSI), MSI on aarch64.

### RTL8125B

The 2.5G chip (MAC version 63) follows Linux's `r8169` sequences for this chip, with the PHY firmware
`rtl_nic/rtl8125b-2.fw`. Link and speed are read from the PHY. Not ported: ASPM, RSS, multi-vector
MSI-X, wake-on-LAN, offloads. QEMU has no model of it and **it has not run on hardware yet**. What a
first trial should show with `r8169.debug=1`:

1. `dmesg | grep '\[r8169\]'`: `found 10ec:8125`, `chip RTL8125B XID 641 MAC version 63`, a MAC address,
   `interrupt: MSI`, the firmware loaded, `eth0: link up 2500 Mbps full-duplex` (1000 on a gigabit
   port).
2. Unplugging and plugging the cable gives `link down`, `link up` and a new DHCP lease.
3. 100 pings to the gateway without loss, also with `-s 1400`; `nettest` passes.
4. `iperf3` for 30 s each way without `RX stall`, `RX backlog` or `TX timeout` lines.
5. The card comes up again after a reboot and after a kexec.
6. With `CONFIG_R8169=m`: `rmmod r8169; modprobe r8169` brings the link back.

If something is wrong, try `r8169.fw=0`, `r8169.speed=100`, `r8169.msi=0`, `r8169.eee=1`, one at a time.

## Audio (Intel HD Audio)

The on-board codec is driven by `drivers/src/hda.rs` behind the same kernel audio server as
virtio-sound; see [audio.md](../audio.md). `snd.backend=auto|virtio|hda` selects the backend.

## HP EliteBook 840 G5 (laptop)

The laptop boots from the same stick, or from its NVMe next to Linux. Everything about it (display,
battery, backlight, touchpad, webcam, Wi-Fi, updating its kernel) is on [laptop.md](laptop.md).

## AMD Zen 4 desktop

A Ryzen 7000 desktop boots. The kernel handles what it needs: several IOAPICs, x2APIC with 32 CPUs,
`sysret` and GS handling on AMD, AMD-Vi detection (`amdvi.off=1` skips it), the `k10temp` temperature
sensor, and the FCH watchdog (`wdt.fch=SECS`; [drivers.md](drivers.md#watchdog)). The suite `zen4boot`
boots a 32-CPU KVM guest with the host's CPU model. The integrated GPU has no driver; a fake backend for
Mesa's AMD drivers exists for tests ([drivers.md](drivers.md#amd-gpu-userspace)). KVM guests run on SVM
([kernel/kvm.md](../kernel/kvm.md)).

LeandrOS has not yet started on the real board. There the console is the firmware framebuffer (no
desktop), the MT7921 Wi-Fi and Bluetooth stay dormant, and USB audio, USB serial, AHCI and AMD CPPC have
no driver. The RTL8125B and the FCH watchdog are untried on hardware.

### First start from a USB stick

This writes nothing to an internal disk, to firmware settings or to boot entries. It needs a person at the
machine, a spare stick of 8 GB or more and a wired USB keyboard.

1. Build with `./scripts/build-all.sh --arch x86_64`. Remove other removable media, card reader cards
   included (`write-usb.sh` accepts any USB disk), and find the stick with `lsblk -o NAME,SIZE,TRAN,RM,MODEL`.
2. Write it, and check that the command line shows `nvme=off`:

   ```sh
   LEANDROS_USB_EXTRA_CMDLINE="nvme=off klog.flush=2 wdog.klog=1" ./scripts/write-usb.sh x86_64 /dev/sdX --gpt --no-keys
   sudo mtype -i /dev/sdX1 ::/limine.conf
   ```

3. Drain any other work of the machine, shut it down, and pick the stick in the firmware's one-time boot
   menu. Secure Boot must be off.
4. After the `NO GPU RENDERER` banner press Ctrl+Alt+F2, log in as `root`, and check `nproc`,
   `dmesg | grep -E 'NVME|SMP|XHCI|r8169|HDA|k10temp|KLOG'` and `cat /proc/net/nic`.
5. `poweroff` or `reboot` (or the power button) and remove the stick; the installed system starts. Read
   the log with `scripts/read-desk-log.sh /dev/sdX -o boot.log`. Without a serial port that log and the
   screen are the only records.

**Watchdog trial**, as a second start: add `wdt.fch=60 wdt.fch.hang=120`. CPU 0 stops on purpose after two
minutes and the chipset must reset the machine about a minute later; in the installed system
`/sys/class/watchdog/watchdog0/bootstatus` shows whether the reset is recorded as the watchdog's (32). The
reset is as hard as a power cut. Never make such a stick the default boot entry: it would reset for ever.

## Limitations

- The stick is the bottleneck of a stick-booted PC: slow writes remain, and the ordering above hides
  them from readers but does not remove them.
- USB: no UAS, no report-protocol HID, no mouse acceleration. Not confirmed on any machine: 64-byte
  xHCI contexts and controllers without 64-bit addressing. AMD, ASMedia and VIA xHCI quirks are not
  ported.
- `usb_storage` waits up to 10 s at boot for a unit that is not ready.
- Legacy (INTx) interrupts are not routed on x86_64; drivers use MSI or poll.
- No IOMMU support.
- NVIDIA: one fixed display mode, no mode setting, no power management; the module build is untested
  on hardware.
- r8169: the receive stall fix (interrupt protocol) has not been confirmed under load on the PC, and
  the RTL8125B has not run.

## Code and tests

| Part | Files |
|---|---|
| USB | `drivers/usb/src/xhci/`, `msc/`, `hid/`, `uvc.rs`, `dma.rs`; `drivers/src/usb_hcd.rs`, `usb_storage.rs`, `usb_hid.rs` |
| Root and log | `drivers/src/blkdev.rs`, `partscan.rs`, `kernel/src/klog.rs` |
| Power | `arch/x86_64/src/power.rs`, `s3.rs`, `kernel/src/power.rs`, `pm.rs`, `pm_s3.rs`, `drivers/src/pci_pm.rs` |
| Keyboard controller | `arch/x86_64/src/keyboard.rs` |
| NVIDIA | `drivers/src/nvidia_probe.rs`, `drivers/nvidia/src/` (`device.rs`, `client.rs`, `uapi.rs`, `uapi_kms.rs`, `selftest.rs`), `ports/openrm/` |
| Network, sound | `drivers/src/r8169.rs`, `r8169_hw.rs`, `netdev.rs`, `hda.rs` |
| Scripts | `scripts/write-usb.sh`, `sparse-write.py`, `read-usb-log.sh`, `nvidia-test-stick.sh` |

Host tests: `drivers/usb/msc-tests` (the transport and SCSI layer against a mock device that injects
faults), `drivers/partscan-tests`, `drivers/r8169-tests`, `drivers/uapi-tests`. Run them with `cargo
test` and an explicit host `--target`, because the repository's cargo configuration selects the kernel
target. In QEMU: `run-qemu.sh <arch> --usb-stick[=gpt]` and `--usb-input`.

## See also

- [README.md](README.md): all targets
- [laptop.md](laptop.md): the Intel laptop
- [drivers.md](drivers.md): the driver crates and their rules
- [servers/block-devices.md](../servers/block-devices.md): block devices in `/dev` and `/sys`, storage options
- [input.md](../input.md): evdev, and how keys reach the console and COSMIC
