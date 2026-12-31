# Loadable kernel modules

A driver or file system can be built into the kernel (`=y`), left out (`=n`) or built as a loadable module (`=m`) that lies in the initrd and is linked into the running kernel at boot or on demand. The configuration language is Kconfig, as in Linux. The module machinery is LeandrOS's own: a small loader, a fixed window of kernel address space, and a table of exported functions (the **kapi**) that is the only way a module reaches the kernel.

**State.** Most shipped defconfigs keep every driver `=y` and leave `CONFIG_MODULES` unset, so their images contain no module. The exception is `x86_64_pc`, the PC release image: disk drivers are modules in the initrd, nearly all other drivers are modules [on the root file system](#modules-on-the-root-file-system). Modules are tested in QEMU and by host tests. On real hardware only V3D has run as a module (Pi 5).

| What | Where |
|---|---|
| Kconfig | [Kconfig](../../Kconfig), [drivers/Kconfig](../../drivers/Kconfig), tools in [scripts/kconfig/](../../scripts/kconfig) |
| Build of modules, checks | [scripts/kmod/](../../scripts/kmod) |
| ABI (header, slots, registration kinds, aliases, parameters) | [lib/kmod-abi](../../lib/kmod-abi) |
| Runtime of a module, shims over the kapi | [lib/kmod-rt](../../lib/kmod-rt), [lib/kmod-kapi](../../lib/kmod-kapi) |
| Loader, registry, gates, exports, autoload, helper | [kernel/src/kmod/](../../kernel/src/kmod), [sched/src/helper.rs](../../sched/src/helper.rs) |
| The modules, slot and boot lists | [modules/](../../modules), [modules/SLOTS](../../modules/SLOTS), [modules/BOOT](../../modules/BOOT) |
| User tools | [userland/kmodctl](../../userland/kmodctl/kmodctl.c), [userland/kmodtools](../../userland/kmodtools/src/main.rs), [lib/modconf](../../lib/modconf/src/lib.rs) |

## 1. Y / M / N, like Linux

Every driver has a Kconfig symbol. A `bool` symbol is `y` or `n`; a `tristate` symbol may also be `m`, but only when `CONFIG_MODULES` is `y`.

```sh
./scripts/menuconfig.sh [--arch x86_64|aarch64]          # TUI, edits ./.config
./scripts/menuconfig.sh defconfig <name|path> [--arch A] # .config from configs/<name>_defconfig
./scripts/menuconfig.sh olddefconfig [--arch A]          # fill symbols added since .config was written
```

The defconfigs are in [configs/](../../configs): `x86_64`, `aarch64`, `x86_64_pc`, `x86_64_laptop`, `rpi5`, `raspi4b`. The `*.config` files there are fragments for test variants (`./scripts/build-all.sh --kconfig <name>`, on the farm `fleet run --kcfg <name>`). `--kconfig` also takes the name of a whole defconfig, one at most and only for its own architecture: `--arch x86_64 --kconfig x86_64_pc`. [to-cargo.py](../../scripts/kconfig/to-cargo.py) turns `.config` into the kernel's Cargo features (`drv-*`) and `target/kconfig-<arch>/kmod-list`, the list of crates to build as modules. [build-all.sh](../../scripts/build-all.sh) calls it on every build; its flags (`--rpi5`, `--nvidia`) are symbol overrides.

| Value | What is built |
|---|---|
| `y` | The driver is compiled into the kernel. |
| `n` | A stub with the same entry points and empty bodies ([drivers/src/stubs/](../../drivers/src/stubs)) is compiled instead, so the callers need no `#[cfg]`. |
| `m` | The kernel gets the stub, and `scripts/kmod/kmod-build.sh` builds `modules/<name>` after the kernel is linked, checks it and puts it into the initrd. A name in `kmod-list` without a crate fails the build. |

Kconfig was chosen over plain Cargo features because dependencies (`VIRTIO_NET depends on NET`) are enforced in one place and a defconfig is a text diff of what a board ships.

## 2. How a module is built and linked

A module is a Rust `staticlib` in `modules/<dash-name>/` that depends on `kmod-rt` and calls `kmod_rt::module!` once. [modules/virtio-rng](../../modules/virtio-rng/src/lib.rs):

```rust
mod kenv { pub use kmod_kapi::{mm, pci, sched}; }
#[path = "../../../drivers/src/virtio_rng.rs"]
mod virtio_rng;
kmod_rt::module! { name: "virtio_rng", init: init,
                   ids: [kmod_rt::pci(0x1af4, 0x1044), kmod_rt::pci(0x1af4, 0x1005)] }
```

- **One source, two builds (the `kenv` seam).** A driver reaches the kernel only through `crate::kenv`. In the kernel `kenv` re-exports the real crates (`drivers/src/kenv.rs`); in a module it re-exports `kmod-kapi`, a shim with the same names whose bodies call the kapi. The module includes the same driver file with `#[path]`. Two copies of a driver would drift apart, and the seam shows which kernel services a driver uses.
- **Fixed slots.** The module window is 256 MiB at `0xffff_ffff_9000_0000` (x86-64) or `0xffff_fe00_0000_0000` (AArch64), divided into 1024 slots of 256 KiB. [modules/SLOTS](../../modules/SLOTS) gives each module `<name> <first_slot> <nslots>`; slots 1022 and 1023 are for tests. A module is linked at its slot address ([kmod.ld](../../scripts/kmod/kmod.ld)), so the loader relocates nothing and an overlap is a build error. A slot reserves address space only; pages are allocated at load.
- **Linked against one kernel.** `scripts/kmod/ksyms.py` writes the addresses of the kernel's `kapi_*` symbols into a linker script, so a module's calls are bound to that kernel binary. The module header carries the kernel's build id (`--build-id=sha1`), and the loader refuses a module with another one. The staged files are `lib/modules/<build-id>/<name>.kmod`, `modules.alias`, `modules.load` and `modules.softdep`; each kernel variant has its own directory. A module therefore works with one build only, and kernel and initrd must come from the same build.
- **Build guards** ([kmodpost.py](../../scripts/kmod/kmodpost.py), message `kmodpost: <guard>: <reason>`): every module has a slot and no two overlap; a module depends only on allowed crates (`kmod-abi`, `kmod-rt`, `kmod-kapi`, `spin`, `bitflags`, a file system's own crates, not `mm`, `sched`, `drivers`, `usb`, `kernel`, `vfs` or `boot`); every undefined symbol is a `kapi_*` one; no kernel symbol is defined in the module; no SIMD or floating-point instruction (the kernel is soft-float); code is never writable and executable. [bidcheck.py](../../scripts/kmod/bidcheck.py) is the last step of the build and fails it when a shipped kernel has no `lib/modules/<its build-id>/` in the initrd.
- **kmod-rt** supplies the `module!` macro (header, id table, entry point), an allocator over the kapi, logging, the panic handler, and the id helpers `pci`, `pci_class`, `usb`, `of`, `sdio`. `owner()` is the id the loader gave the module; everything the module registers carries it.

## 3. The kapi export table

The kapi is a table of `extern "C"` functions in [kernel/src/kmod/exports/](../../kernel/src/kmod/exports), one file per group. There is no general symbol export as in Linux. The `ksymtab!` macro in `exports/mod.rs` builds the table and counts it (`NEXPORTS`). An exported function is ABI: `KMOD_ABI_VERSION` is 3.

| Group | Files | Contents |
|---|---|---|
| Core | `core_.rs`, `common.rs`, `param.rs` | log, panic, allocator, mutex, semaphore, spin lock, sleep and delay, time, hrtimers, kernel threads, the command line, user copies, firmware loading, `/proc` entries, parameters |
| PCI, memory | `pci.rs` | find and configure devices, map BARs, `ioremap`, DMA memory, pages, `hwrng_register` |
| Network, interrupts, power | `net.rs`, `irq.rs`, `pm.rs` | `netdev_register`, IRQ and MSI-X, tick callbacks, wait queues, power hooks ordered by phase |
| Sound | `snd.rs` | `snd_register` (playback, capture, jack) for the PipeWire server |
| Block | `blk.rs` | disks |
| Wi-Fi | `wifi.rs` | radios; the manager itself with `WIFI_STACK=m` |
| Input | `input.rs` | evdev devices and events |
| USB, Bluetooth | `usbfn.rs`, `hci.rs` | interrupt, bulk, control and isochronous pipes, the class registry, device reset, HCI transports |
| Video | `v4l2.rs` | cameras |
| Graphics | `drm.rs`, `gfx.rs`, `vgpu.rs`, `v3d.rs`, `nvrm.rs` | KMS and DRM tables, fences and syncobjs, the virtio-gpu and V3D tables, what NVIDIA's OpenRM needs |
| File systems | `fs.rs`, `fsk.rs` | file-system types, character and block devices, page cache, name cache ([fs-module-abi.md](../design/fs-module-abi.md)) |
| Sensors, power | `thermal.rs`, `powercap.rs`, `msr.rs`, `smn.rs`, `acpi.rs` | thermal zones, hwmon chips, RAPL zones, MSR and AMD SMN reads, ACPI notifications |
| I2C, KVM | `i2c.rs`, `kvm.rs` | adapters and clients ([i2c.md](i2c.md)); what `/dev/kvm` needs ([kvm.md](kvm.md)) |
| Raspberry Pi | `plat.rs`, `rp1.rs`, `pi5pins.rs`, `dma40.rs` | device-tree claims, RP1, pins, DMA channels |

**Registrations have an owner.** Whatever a module hands to the kernel is recorded with its owner id and a `RegKind` (thread, netdev, IRQ, PCI device, tick, power hook, sound card, disk, input device, DRM table and so on). `RegKind` is a number, not an `enum`, so a wrong value from a module is an error and not undefined behaviour. When `init` fails or the module is unloaded, the loader takes back every registration of that owner before the pages are freed. A kind that has no way back keeps the module in memory.

**Calls into a module pass a gate** ([gate.rs](../../kernel/src/kmod/gate.rs)). The gate counts the calls that are inside, so an unload can close it and wait until they have left. A call that enters a module runs under that module's generation (`sched::kmodgen`), also when another module's code led there.

**Fixed register addresses.** A module for a block at a constant address (the Raspberry Pi drivers) asks `kmod_kapi::plat::board_is(...)` before it maps anything and returns `-19` on another board. The answer is the board the kernel was built for, not the device tree.

## 4. Loading

### System calls and tools

`init_module(2)`, `finit_module(2)` and `delete_module(2)` need `CAP_SYS_MODULE` in the initial user namespace. An image is at most 16 MiB. With `kmod=0` all three answer `EPERM`.

| Tool | Use |
|---|---|
| `kmodctl list \| load <path> \| unload <name> \| rmmod <name> \| info <path>` | The small native tool; `info` prints a module's header. |
| `modprobe [-r] [-n] [-q] [-v] [-a] <name\|path\|modalias>` | Names ignore `-` and `_`. A modalias (`pci:v…d…`, `usb:v…p…`, `of:N*T*C<compatible>`, `fs-<type>`, `char-major-<M>-<m>`) is resolved through `modules.alias`. Soft dependencies load first, and `-r` removes them when no other loaded module has them. `-C`, `-c`, `-i`, `-b`, `-D`, `-R` and `--first-time` work as in kmod. |
| `insmod <path> [params]`, `rmmod [-f] [-w] <name>` | |
| `lsmod` | `/proc/modules` in lsmod's layout. |
| `modinfo [-F field] <name\|path>` | filename, name, alias, depends, softdep, abi, machine, buildid. |
| `depmod` | Does nothing. A build with `MODULES_ON_ROOT` writes a `modules.dep` in the Linux layout for other tools; `modprobe` reads `modules.softdep`. |

The Linux names are one program, `kmod`, linked as the others in `/bin` and `/usr/sbin`. `modprobe` reads `/etc/modprobe.d` (`alias`, `options`, `install`, `remove`, `blacklist`, `softdep`) and `modprobe.blacklist=`.

**`/proc/modules`** has one line per module: `<name> <size> <regs> - <state> 0x<base>`. `regs` is the number of its registrations; the state is `Loading`, `Live`, `Unloading`, `Failed` or `Zombie`. `/proc/kmod_buildid` is the kernel's build id.

### Parameters

The last argument of `init_module` and `finit_module` is `name=value name2 ...` (at most 4095 bytes; a name alone means `1`). Drivers read their settings as `<module>.<name>=<value>` words of the command line, so a loaded module sees a command line of its own: the kernel's without the words that the parameters replace, then the parameters. `/sys/module/<module>/parameters` shows them. A value with white space, control or non-ASCII characters is `EINVAL`. A name the module does not know is logged and ignored. Secrets (`psk`, `password`, ...) are dropped with a log line. A setting whose prefix is not the module's name (`rapl.sim`, `wifi.*`) can only be given on the kernel command line.

### Kernel command line

| Option | Effect |
|---|---|
| `kmod=0` | No module window and no loading. If the initrd's `modules.load` lists modules, the kernel logs an error. |
| `modules.load=a,b,c` | Replaces the initrd's `modules.load` for this boot. |
| `modules.blacklist=a,b`, `modprobe.blacklist=a,b` | These modules are not loaded from the early list or by an alias (a file-system type's name works too). A load by hand (`kmodctl load`, `insmod`) still works. |
| `kmod.helper=0`, `=1` | `0` keeps the kernel from asking `modprobe`, `1` lets it ask in any build. Without the option it asks when the initrd carries modules. |

### The early list

The initrd carries `lib/modules/<build-id>/*.kmod`. [modules/BOOT](../../modules/BOOT) names the modules that are loaded first, in this order: `virtio_blk`, `nvme`, `ahci`, `usb_storage`, `sdhci`, `virtio_gpu`. `virtio_blk` is first because the root is by default the first block device. Only names built `=m` are used; a name without a crate fails the build unless the word `optional` follows it. The word `console` marks a driver that is needed early only where the firmware leaves no console (see [below](#modules-on-the-root-file-system)).

### Aliases and autoload

`kmod-build.sh` writes `modules.alias` from each module's id table (parsed by `kmod_abi::alias`; `*` matches anything):

```
pci  <vendor> <device> <module>
pci  <vendor> <device> <class6> <mask6> <module>
usb  <vid> <pid> <class> <subclass> <proto|*> <module>
of   <compatible> <module>
sdio <vendor> <device|*> <module>
fs   <type> <module>
char <major> <minor> <module>
devnode <name> <major> <minor> <mode> <module>
```

When a device appears that no built-in driver claims, the kernel loads the module that an alias names: PCI devices during the scan, USB devices at enumeration, device-tree devices through the platform registry (`drivers/src/platform.rs`). `mount` of an unknown type loads by the `fs` line, and the first open of a character device without a driver by the `char` line; a `devnode` line makes that node exist from boot. `sdio` lines are parsed, but nothing asks for them: the kernel does not enumerate SDIO, and `brcmf`, which contains the only SDIO host in use, loads by its device-tree alias `brcm,bcm4329-fmac`.

### The modprobe helper

In a build with modules the kernel's own requests go through the `modprobe` program, as on Linux, so that `/etc/modprobe.d` counts for them. This starts with init's `pivot_root`. Everything before it (PCI, device tree, USB devices present at boot, the root file system) is loaded directly and obeys the command line only. Code: [kernel/src/kmod/helper.rs](../../kernel/src/kmod/helper.rs), [sched/src/helper.rs](../../sched/src/helper.rs).

- **Requests.** `mount` of an unknown type asks for `fs-<type>`, the open of a character node without a driver for `char-major-<M>-<m>`, a USB interface without a driver for its `usb:` modalias, and a device-tree device announced after the start for `of:N*T*C<compatible>`. The kernel runs `<path> -q -- <alias>`, waits for its end and looks again. `mount` asks before it holds the mount point.
- **`/proc/sys/kernel/modprobe`** holds the path, at first `/usr/sbin/modprobe`. Only root of the initial user namespace with `CAP_SYS_MODULE` writes it. When it is empty the kernel loads nothing by itself.
- **What runs.** A new task, not a child of the caller: root with all capabilities, the initial namespaces, default limits, cwd `/`, descriptors 0 to 2 on `/dev/null`, environment `HOME=/ TERM=linux PATH=/sbin:/usr/sbin:/bin:/usr/bin`.
- **Limits.** 50 helpers at once; a further request waits up to 5 s for a place and then fails. A request waits at most 30 s for its helper. A caller that stops waiting leaves the helper running, and the helper keeps its place until it ends. Requests caused by a helper's own children nest four deep at most.
- **Fallback.** Only when the program file does not exist does the kernel load the module directly, without `modprobe.d`, and log it. A program that exists but cannot run (no permission, missing interpreter, no memory, a signal) loads nothing, so a `blacklist` or `install` line is never passed by. If it ran and failed or refused, that is the answer.
- **USB.** The hot-plug scan does not wait. A thread of its own asks for the modules of a device's interfaces while the device is configured. Until the helpers have ended, the function is kept from the catch-all drivers (usbfs), and it goes to the specific driver when the module registers it. After 180 s it goes to any driver that wants it; if none does, it is dropped, and a module loaded later gets the device only after a replug. Devices with the same ids and interfaces share one request.
- As on Linux, an open of a node that no driver claims starts a process each time, also for an unprivileged user who may open the node.

## 5. A root disk on a module

A block driver can be a module although the root file system is on its disk, because the initrd does not come from that disk through the driver:

1. Limine (x86-64, USB-stick image) or the Pi firmware (`initramfs initrd.cpio` in `config.txt`) reads the initrd into memory next to the kernel.
2. The kernel's built-in cpio reader takes `lib/modules/<build-id>/` out of it (`extract_binary_from_initrd` in [kernel/src/init.rs](../../kernel/src/init.rs)).
3. The early list is loaded, the drivers register their disks, and the usual wait for the root finds it.

So NVMe, virtio-blk, USB storage and SDHCI can be `=m`, and with `F2FS_FS=m` the root file system too. An initrd from another build has no matching directory, and the root never appears. Except for `x86_64_pc` the shipped configurations keep the root drivers `=y`: a root on a module has only been tested in QEMU, and a failure there is a machine that does not boot.

### Modules on the root file system

`CONFIG_MODULES_ON_ROOT=y` (only in `x86_64_pc_defconfig`) splits the modules of a build. [split.py](../../scripts/kmod/split.py) does it after the modules are built.

| Place | Content |
|---|---|
| Initrd | The disk drivers of `modules/BOOT`; a `console` driver where the firmware leaves no console (AArch64); the root's file system if it is a module; the names in `CONFIG_INITRD_MODULES`; the soft dependencies of these. `modules.root` lists the modules that only the root has, which tells the kernel that the build is split. |
| Root, `/lib/modules/<build-id>/` | Every module, the initrd's too, with `modules.alias`, `modules.softdep` and `modules.dep`. |

F2FS stays built in: as a module it cannot remount a read-only root and has no `/sys/fs/f2fs`. As modules `ext4` and `xfs` are read-only. `NVIDIA` is off in this configuration.

**Start.** The kernel loads the disk drivers from the initrd whatever hardware there is, then the initrd's modules for the devices it finds. A device whose module is on the root waits. When init has made the root the new `/` (`pivot_root`), the kernel asks `modprobe` for the waiting devices in five stages ([coldplug.rs](../../kernel/src/kmod/coldplug.rs)): `display`, `input`, `pci`, `platform`, `usb`.

- A stage is one `modprobe` call with the modaliases of all its devices, so `modprobe.d` and `modules.blacklist=` count.
- Init waits at most 30 s for `display` and `input`. The other stages run beside the start of the system.
- If a stage has not ended after 30 s, each of its devices gets a request of its own, so a module that hangs holds up only its own device.
- `kmod.helper=0`, or a root without `modprobe`, leaves only the initrd's modules.

**When the root does not appear**, the kernel names each PCI disk controller without a driver and the reason: `[kmod] root disk not found yet: disk controller ...`. If kernel and root are from different builds, init prints `modules: WARNING: the root file system has no /lib/modules/<id>`.

## 6. Which drivers are modules

All tristate symbols. The default is `y` unless the table says otherwise. "Unload" says whether `rmmod` can remove the module (it has an `exit`).

| Kconfig | Module | What it is | Unload |
|---|---|---|---|
| `KMOD_HELLO` (default `n`) | `hello` | test module, device-tree alias `leandros,test` | yes |
| `VIRTIO_RNG` | `virtio_rng` | PCI 1af4:1044 and 1005 | yes |
| `VIRTIO_NET` | `virtio_net` | network card; MSI-X on x86-64, INTx on AArch64 | yes |
| `VIRTIO_SND` | `virtio_snd` | sound | yes |
| `VIRTIO_BLK` | `virtio_blk` | disk, first in the early list | no |
| `VIRTIO_KEYBOARD` | `virtio_keyboard` | input | yes |
| `VIRTIO_GPU` | `virtio_gpu` | PCI 1af4:1050, in the early list; `=m` with `configs/vgpumod.config` | no |
| `NVME` | `nvme` | disk, in the early list | yes |
| `AHCI` (default `n`) | `ahci` | SATA disks and optical drives ([drivers.md](../hardware/drivers.md#ahci-sata)), in the early list | yes |
| `USB_STORAGE` | `usb_storage` | USB disks, in the early list | yes |
| `SDHCI` | `sdhci` | SD and eMMC host of the Pi 4 and Pi 5 (aliases `brcm,bcm2712-sdhci`, `brcm,bcm2711-emmc2`), in the early list; same device names as built in (`vdb`, `vdc`, `mmcblk0`, `/proc/leandros_sd`) | no |
| `E1000E`, `ENA`, `R8169`, `MACB` | `e1000e`, `ena`, `r8169`, `macb` | network cards (`macb`: Pi 5) | yes; `macb` no |
| `IWLWIFI`, `MT7921` (default `n`), `BRCMF` | `iwlwifi`, `mt7921`, `brcmf` | Wi-Fi radios (`brcmf`: Pi 5) | `mt7921` only |
| `WIFI_STACK` | `wifi_stack` | the Wi-Fi manager; see below | no |
| `BT` | `bt` | Bluetooth HCI over USB (Intel) | no |
| `HDA` | `hda` | Intel HD Audio: playback, capture, jack | yes |
| `HDMI_AUDIO` | `hdmi_audio` | Pi 5 HDMI sound | no |
| `USB_HID` | `usb_hid` | boot-protocol keyboards and mice | yes |
| `USB_VIDEO_CLASS` | `uvc` | cameras | yes |
| `USB_DEVIO` (default `n`) | `usbfs` | `/dev/bus/usb`; see below | yes |
| `I915` | `i915` | Intel graphics, alias `8086:* class 030000` | no |
| `AMDGPU` | `amdgpu` | the fake amdgpu backend (`amdgpu.fake=1`), alias `1002:* class 030000`; `=m` with `configs/amdgpumod.config` | no |
| `NVIDIA` (default `n`, x86-64) | `nvidia` | see below | while no GPU is in use |
| `V3D` | `v3d` | Pi 5 3D | no |
| `RPI_HEVC` (default `n`; `y` in `rpi5_defconfig`) | `rpi_hevc` | Pi 5 HEVC decoder | no |
| `KVM` (default `n`; `y` in `x86_64_defconfig`) | `kvm` | `/dev/kvm`; see below | no |
| `I2C_I801` (default `m`) | `i2c_i801` | Intel SMBus host ([i2c.md](i2c.md)) | yes |
| `THERMAL`, `THERMAL_SIM` (default `n`) | `thermal`, `thermal_sim` | thermal and hwmon core, and a simulated sensor for tests | core no, simulator yes |
| `ACPI_THERMAL`, `BCM2711_THERMAL`, `SENSORS_CORETEMP`, `SENSORS_K10TEMP`, `INTEL_PCH_THERMAL` | `acpi_thermal`, `bcm2711_thermal`, `coretemp`, `k10temp`, `intel_pch_thermal` | temperature sensors | yes |
| `INTEL_RAPL` | `intel_rapl` | power zones in `/sys/class/powercap` | yes |
| `XFS_FS`, `FAT_FS`, `EXT4_FS`, `F2FS_FS`, `FUSE_FS`, `OVERLAY_FS` | `xfs`, `fat`, `ext4`, `f2fs`, `fuse`, `overlay` | file systems; see below | yes, while nothing is mounted |

A symbol with default `m` is built in when `CONFIG_MODULES` is unset. The platform pieces (RP1, the bcm2712 blocks, PS/2 mouse, I2C-HID and others) are `bool`.

A module that hands the kernel a table that cannot be withdrawn (KMS and DRM tables, the virtio-gpu, V3D, HEVC, Wi-Fi, thermal-core and KVM tables) is permanent: it has no `exit` and `rmmod` answers `EBUSY`.

### Graphics: i915, amdgpu, virtio-gpu, V3D

- **`i915`** registers its KMS and DRM tables with `kapi_kms_register` and `kapi_drm_register`, and backlight and power hooks with `kapi_backlight_register` and `kapi_pm_register2`. The DRM shims are in `lib/kmod-gpu`, which `nvidia` uses too. `init` answers `-19` only before the first registration (`i915.off=1`, no Intel display).
- **`virtio_gpu`.** The kernel keeps DRM, KMS and the console behind `drivers::vgpu` and reaches the device through the `KVirtioGpuOps` table that the module registers (`kapi_vgpu_register`, then `kapi_vgpu_ready`). On x86-64 the console reuses the firmware's surface; on AArch64 the module programs its own scanout (`[VGPU] console attached WxH`).
- **`v3d`.** DRM keeps the buffer table, address allocator, PRIME and syncobjs and calls the driver through the `KV3dOps` table (`kapi_v3d_register`); the scanout sink stays in the kernel. `modules.blacklist=v3d` and a later `kmodctl load v3d` bring `card0` up after boot. A good load logs `[v3d] mmu irq mode=irq`.

### NVIDIA (OpenRM) as nvidia.kmod

`NVIDIA` is x86-64 only and `n` in every defconfig. Both `y` and `m` need NVIDIA's `libnvrm.a` from `ports/openrm/build.sh`, which `build-all.sh` builds when `NVIDIA` is not `n`.

- **`=y`** (or `build-all.sh --nvidia`, which wins over `NVIDIA=m`): OpenRM is linked into the kernel and `nvidia_rm::init` runs at boot.
- **`=m`**: `kmod-build.sh` links `modules/nvidia` with `libnvrm.a` into `nvidia.kmod` (about 10 MiB, slots 384 to 447) and stages it with the GSP firmware. Without `libnvrm.a` the module is skipped with a message.
- **Load.** The alias `pci 10de * class 03xxxx` loads it for any NVIDIA display or 3D function. `init` answers `-19` without such a device, unless `nvrm.testdev=VVVV:DDDD` names a present PCI function (QEMU's `-device edu` is `1234:11e8`) or `nvrm.selftest=abi` asks for the self-test that needs no device. The `nvrm.*` options are those of the built-in driver (`nvrm.start=1` brings a real GPU up).
- **Unload.** While no GPU registered DRM or KMS, `rmmod nvidia` works: `exit` waits for the `[nvrm]` thread and shuts the resource manager down, and the kernel takes back the rest. After that the module is permanent (`EAGAIN`, "display in use").
- **How it stays a module.** `drivers/nvidia` reaches the kernel only through `crate::kenv`; `scripts/nvidia/seamcheck.sh` checks it.
- **Test.** Suite `nvmod`: without a GPU the load answers `ENODEV`; with `-device edu` and `nvrm.testdev` it loads, runs the device tests, and unloads and reloads three times with no registration or DMA page left. It is skipped without `libnvrm.a`.
- **Not tested on hardware:** firmware start from the module, NVK, DRM and KMS registration.

### Wi-Fi: wifi_stack, brcmf

`WIFI_STACK` has no default. The Wi-Fi drivers select it, so it is `m` only when every Wi-Fi driver is `m` or `n` and `WIFI_SIM` is off. `modules/wifi-stack` holds the manager, the radio classes and the crypto; the kernel keeps `wifi_api` (the registry for netctl, events, profiles) and forwards to the module through the `KWifiClassOps` table (`drivers/src/wifi_shim.rs`, `kapi_wifi_class_register`; `-19` until it is loaded). The driver modules declare `softdep = ["wifi_stack"]`. Self-test: `wifi_stack.selftest=1`. Variant `configs/wifimod.config`, suite `wifimod`. Real radios over the stack as a module are untested on hardware.

`brcmf` gets the SDIO pins and the radio's power line through `kapi_pi5_pins`, which answers only a module of that name, and returns `-19` when the chip is not a BCM2712.

### KVM as kvm.kmod

`modules/kvm` compiles the unchanged body of `/dev/kvm` (`kernel/src/kvm`) over its own `kenv.rs`, in which every service is a `kapi_kvm_*` call. The kernel keeps what must be there from boot (`KVM_HOST`: the EL2 entry and world switch on AArch64, VMRUN on x86-64) and the facade `kernel/src/kvm_slot.rs`. `kapi_kvm_register` runs the body's `init` and publishes its table only when that succeeded. The line `char 10 232` loads the module on the first open of `/dev/kvm`, and `devnode kvm 10 232 0666` makes the node exist from boot. Variant `configs/kvmmod.config`; the `kvm.*` options are read through `kapi_cmdline`. See [kvm.md](kvm.md).

### Pi 5 media: rpi_hevc, hdmi_audio

- **`rpi_hevc`** is the hardware core of the decoder. The V4L2 side (`kernel/src/v4l2/hevc*.rs`, `/dev/video19`, `/dev/video20`, `/dev/media2`) stays in the kernel and calls the core through the `KHevcOps` table (`kapi_hevc_register`). The nodes exist from boot; until the module is loaded an open answers `ENODEV`. It loads by the alias `leandros,rpi5-hevc-dec`. The stress clips are only in the built-in driver. Variant `configs/hevcmod.config`.
- **`hdmi_audio`** reaches the hardware through `kenv::hdmi`. The boot probe stays in the kernel, and the module's `init` answers `-19` when the probe did not run.

### Thermal core and sensors

`modules/thermal` is the thermal and hwmon core (registry, a 250 ms cache, `emul_temp`); the files in `/sys/class/thermal` and `/sys/class/hwmon` are always served by the kernel (`drivers/src/thermal_shim.rs`, `servers/sysfs/src/thermal.rs`). The sensor modules are providers and unload; load the core first. `thermal_sim` is a sensor without hardware (zone `thermal-sim`, chip `simtemp`; `thermal.sim=1` announces it for autoload). Variants: `configs/thermsim.config` (both built in), `configs/thermmod.config` (both modules). Provider ABI: `lib/kmod-abi/src/thermal.rs`.

### xfs as xfs.kmod

`XFS_FS=m` builds `modules/xfs` from the same `servers/xfs` crate as the built-in server, over the `kapi_fs_*` group ([fs-module-abi.md](../design/fs-module-abi.md)). `mount -t xfs` loads it by the alias `fs xfs`. `rmmod xfs` is `EAGAIN` while a volume is mounted, and `modules.blacklist=xfs` makes the mount fail with `ENODEV`. The `xfs.*` options work for both builds. Suite `fsmod`, variant `configs/xfsmod.config`.

### FAT as fat.kmod

`FAT_FS=m` builds `modules/fat` from `servers/fat`. One module registers `vfat` and `exfat`. A mount that asks to write answers `EROFS` unless the command line has `fat.rw=1`. Suite `fatmod`.

### ext4 as ext4.kmod

`EXT4_FS=m` builds `modules/ext4` from `servers/ext4`. One module registers `ext4`, `ext3` and `ext2`, all read-only: `ext4.rw=1` needs the built-in server. Suite `ext4mod`.

### f2fs as f2fs.kmod

`F2FS_FS=m` builds `modules/f2fs` from `servers/f2fs`; `kenv.rs` chooses between the kernel crates and `kenv_mod.rs`, the same names over the kapi.

- `mount -t f2fs` loads it, read-write. This also works for the root: `init` mounts `/dev/root` from the initrd, where the module lies. A system whose root is f2fs never unloads it.
- The volumes are ordinary mounts of the generic path (`kernel/src/fstype.rs`), like those of xfs.
- Different from the built-in server: `/sys/fs/f2fs`, `/proc/f2fsstat` and the f2fs lines of `iostat=` are missing. A volume that was mounted read-only cannot be remounted read-write (`EROFS`). A volume that was remounted read-only keeps the write fence of its device until the unmount. Data is copied once more on its way through the page cache.
- An SD card behind `sdhci` has no raw access for modules, so its volumes need `F2FS_FS=y`.

Suite `f2fsmod`, variant `configs/f2fsmod.config`.

### fuse as fuse.ko

`FUSE_FS=m` builds `modules/fuse` from `servers/fuse`. The module owns `/dev/fuse` (char 10:229) and the type `fuse`. `mount -t fuse[.sub]` loads it, and so does an open of the node. `rmmod fuse` is `EAGAIN` while a mount exists or `/dev/fuse` is open. Suite `fusemod`, variant `configs/fusemod.config`.

`OVERLAY_FS=m` builds `modules/overlay` the same way (suite `ovlmod`, variant `configs/ovlmod.config`).

### usbfs as usbfs.kmod (CONFIG_USB_DEVIO)

`/dev/bus/usb/BBB/DDD` (char 189, minor `(bus-1)*128 + devnum-1`, mode 0600) with the USBDEVFS ioctls that libusb needs, for devices that no specific driver wants. `=m` builds `modules/usbfs` (alias `usb * * * * *`); `=y` compiles the same source into the kernel (`kernel/src/usbfs_builtin.rs`).

- **A fallback driver.** A class driver whose ids are all wildcards is tried after every specific driver, is never offered audio or Bluetooth functions, and does not keep a specific module from being loaded. A specific module loaded after usbfs claimed a device takes it only after a replug.
- **Supported:** `GET_CAPABILITIES`, `CLAIMINTERFACE`, `RELEASEINTERFACE`, `SETINTERFACE`, `SETCONFIGURATION` (the current one), `GETDRIVER` and `IOCTL` disconnect/connect (`ENODATA`), `DISCONNECT_CLAIM`, `CONNECTINFO`, `GET_SPEED`, `CLEAR_HALT`, `RESETEP`, `CONTROL`, `BULK`, `SUBMITURB` (control, bulk, interrupt), `REAPURB`, `REAPURBNDELAY`, `DISCARDURB`, `RESET`, poll (`POLLOUT` for a completed URB, `POLLHUP|POLLERR` after an unplug), and `read()` of the device and configuration descriptors.
- **Not supported:** isochronous URBs, other configurations, streams, `mmap`.
- **`USBDEVFS_RESET`** resets the port, addresses the device again, compares its descriptors and restores the configuration and the claimed interfaces. Claims, node and device number stay; pending URBs end with `ENOENT`. It answers `EBUSY`, with nothing done, for a hub, a device that another driver uses, or a port that stays busy for 10 s. A device that left or changed answers `ENODEV` and is enumerated again.
- **Limits.** URBs of one endpoint complete in the order they were submitted. One open file has at most 16 MiB of URB memory (`ENOMEM`), and there are at most 32 workers. A pending IN transfer polls the controller with sleeps that grow to 40 ms. A kill ends a process's transfers and waits.
- **Test.** Suite `usbfs` (variant `usbfsmod`, or `usbfsy` for the built-in driver; guest program `userland/usbfstest`).

## 7. What a module cannot do, and why

- **It is tied to one kernel build** (section 2).
- **It must fit its slots.** A driver that grows needs a new line in `modules/SLOTS`.
- **It reaches only the kapi.** Anything else needs a new export, which is then ABI.
- **It is unloaded only if it has an `exit`**, and only when the kernel can take back everything it registered.
- **Crash and boot paths stay in the kernel.** Panic output, the kept kernel log, the stop of devices before a kexec and the console cannot depend on a module. A module registers its shutdown, suspend and kexec hooks through the kapi power table.
- **Some modules do less than the built-in driver:**
  - `usb_storage`: no I/O from interrupt context, no `usbms.*` latency options, no I/O statistics, no background poll for units that are not ready (it waits 3 s, then declines the interface).
  - `usb_hid`: boot-protocol keyboards and mice only, with generic device names.
  - `bt`: USB transport only.
  - `virtio_net`: `/proc/net` shows `rx_irq_count` as 0.
  - `sdhci`: reports a fixed capacity of 256 GiB.
  - `f2fs`, `ext4`, `fat`: see their sections.

## Unloading modules

`rmmod <name>`, `modprobe -r <name>` or `kmodctl rmmod <name>` call `delete_module(2)`. A load of the same file afterwards starts a new generation.

### The order

`sys_delete_module` ([kernel/src/kmod/sys.rs](../../kernel/src/kmod/sys.rs)):

1. A module without `exit`, or one that is being loaded or unloaded, is `EBUSY`.
2. The users are checked while the gates are still open, so a refusal disturbs nothing: `EAGAIN`.
3. The upper gate (calls from the kernel into the module) is closed and drained, 2 s at most. The users are checked again, because one may have come in between; a refusal opens the gate again.
4. The module's network interfaces are removed (`unbind_upper`).
5. The module's threads are told to stop.
6. The `unload_quiesce` hooks of the module's power tables run, while bus mastering and interrupts still work.
7. `quiesce_pci` switches INTx, MSI, MSI-X and bus mastering off.
8. The lower gate (calls from the module into the kernel) is closed and drained, 5 s at most.
9. `exit` runs on a kernel thread of its own, 5 s at most.
10. The kernel takes back the registrations, unmaps the image with one TLB shootdown and frees the pages and the slot. If a CPU has not acknowledged the shootdown, the frames and the slot are kept until it has.

`unload_quiesce` is a hook of its own because after step 7 the device answers nothing: a driver that must stop its device in order (queues off, flush, controller shutdown) does it there, and its `exit` only forgets. It is not the `shutdown` hook, which is for a reboot.

### What the caller sees

| Answer | Meaning |
|---|---|
| `EAGAIN` (`EWOULDBLOCK`, as on Linux) | The module is in use and stays fully live. The kernel log says why. |
| `EBUSY` | The module cannot be unloaded (no `exit`, permanent, `Failed`, `Zombie`), or is coming or going. |
| `ENOENT` | No module of that name is loaded. |
| `EPERM` | No `CAP_SYS_MODULE`, or `kmod=0`. |

What keeps a module in use:

- an open descriptor on its disk or one of the partitions, also one in flight in an `SCM_RIGHTS` message, and a loop device bound to them;
- a mount of its disk, a mount in progress, and a detached mount that still uses the disk;
- a mounted volume of its file-system type, or an open `/dev/fuse`;
- an open `/dev/video0` (cameras);
- an open `/dev/pipewire` (sound modules);
- DRM or KMS use, which never ends;
- another module that depends on it.

Input devices, random-number sources and USB class drivers do not keep a module: they are detached. A network interface is removed, with its addresses, and a later load registers a new one.

**Zombie.** If a gate does not drain, `exit` does not return in time, or a registration is left that the kernel cannot take back, the module becomes `Zombie` in `/proc/modules` (`ZOMBIE:` on the console). Its slot and image stay, its gates stay closed and its name cannot be loaded again until a reboot. The fixtures `kmbad_hang` and `kmbad_leak` test this.

**A failed `init`.** The upper gate is closed and drained, the registrations are taken back and the pages freed; the load can be tried again. If the failed `init` left something that cannot be taken back, the module stays listed as `Failed`, and a further load answers `EBUSY` until a reboot.

**Disks.** `kapi_blk_remove` waits up to 5 s for the requests that are inside the module's block functions. 0 means that none is left and none will come, so the module may free the disk; 1 means that the memory has to stay.

**DMA pages.** Pages that a module still owns after `exit` are logged (`exit left N DMA pages owned`) and never freed: without an IOMMU the device might still write to them.

## 8. Testing

| Test | What it covers |
|---|---|
| `ktest=kmodkapi`, `kmodload`, `kmodflush` ([kernel/src/ktest.rs](../../kernel/src/ktest.rs)) | the exports and the release of every registration kind after a failed `init`; the loader; the unmap of the module window |
| `scripts/kmod/selftest.sh <arch>` | the build pipeline |
| `scripts/kmod/autoloadtest.sh <module>` | a kernel with that driver `=m`: the device works through alias autoload, and not when the module is blacklisted |
| `scripts/kmod/rootmodtest.sh <nvme\|usb_storage\|sdhci>` | the root on a storage driver built `=m` |
| suite `kexecblk` | a kernel with `VIRTIO_BLK=m` is started by kexec and mounts its root |
| suite `kmodsuite` | a private `=m` build in QEMU: load and unload cycles of `virtio_net` (with DHCP and a ping each time) and `nvme` (refused while a descriptor is open), loads of the other drivers, the Pi modules on a machine that is not a Pi (each answers `ENODEV` and touches no register), parameters, the tools, and that the kernel's own loading obeys `/etc/modprobe.d` |
| suite `pcmod` | six boots of the PC release configuration: every driver in its right place (initrd or root), the order of the coldplug, a blacklist, an install target on NVMe behind `BLKROSET`, a module that hangs, and a missing root driver named on the console. `fleet run <sha> --suite pcmod --kcfg x86_64_pc --arch x86_64` |
| suite `ahci` with `--kcfg ahci` or `--kcfg ahcimod` | the SATA driver built in and as a module |
| suites `fsmod`, `fatmod`, `ext4mod`, `f2fsmod`, `fusemod`, `ovlmod` | the file systems as modules |
| suites `nvmod`, `wifimod`, `usbfs`, `usbhelper`, `kvmgen` | NVIDIA, the Wi-Fi stack, usbfs, the helper for USB devices, KVM as a module |
| `scripts/kmod/unloadtest.sh`, `e1000etest.sh`, `kmodregress.sh` | unload cases by hand, ten reloads of e1000e under traffic with a leak check |
| `usbunplugtest.py` | USB unplug and devices that are not ready |

## Adding a new module

1. Make the Kconfig symbol `tristate` in [drivers/Kconfig](../../drivers/Kconfig) and add a stub in `drivers/src/stubs/` with the entry points that other code calls.
2. Put the driver behind a `kenv` seam, so that no `use crate::...` reaches past it.
3. Add `modules/<dash-name>/` (a `staticlib` with `kmod_rt::module!`, the driver by `#[path]`, `kenv` re-exporting `kmod_kapi`) and a line in [modules/SLOTS](../../modules/SLOTS).
4. Add the missing `kapi_*` exports in `kernel/src/kmod/exports/` (a `sym!` line in the `ksymtab!` list), with a `RegKind` when a new kind of registration must be taken back.
5. Declare the device ids in `module!`, so that `modules.alias` gets its lines. If the module must be there before the root, add it to [modules/BOOT](../../modules/BOOT).
6. Build with the symbol `=m` for both architectures and read the `kmodpost:` messages.
7. Add a case to `autoloadtest.sh`, and to `kmodkapi` for new exports.
8. Check that the default kernel (`=y`) still builds and passes.

## See also

- [boot.md](boot.md): Limine and the initrd
- [../design/fs-module-abi.md](../design/fs-module-abi.md): file systems as modules
- [../getting-started/building.md](../getting-started/building.md#kernel-configuration-kconfig): `menuconfig.sh` and the defconfigs
