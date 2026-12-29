# Loadable kernel modules

LeandrOS drivers can be built into the kernel (`=y`), left out (`=n`) or, for a growing list, built as a **loadable module** (`=m`) that lives in the initrd and is linked into the running kernel at boot or on demand. The configuration language is Kconfig, as in Linux; the module machinery is entirely LeandrOS's own: a small ELF loader, a fixed window of kernel address space, and an exported function table (the **kapi**) that is the only way a module reaches the kernel.

> **Status.** Everything here is tested in QEMU (and by host-side tests); of the modules, V3D has also run on the real Pi 5. The shipped defconfigs keep every driver `=y` and have `CONFIG_MODULES` unset, so a stock image contains no modules. `=m` is opt-in.

Source map: Kconfig in [Kconfig](../../Kconfig) and [drivers/Kconfig](../../drivers/Kconfig); tooling in [scripts/kconfig/](../../scripts/kconfig) and [scripts/kmod/](../../scripts/kmod); the ABI in [lib/kmod-abi](../../lib/kmod-abi); the module runtime in [lib/kmod-rt](../../lib/kmod-rt) and [lib/kmod-kapi](../../lib/kmod-kapi); the kernel side in [kernel/src/kmod/](../../kernel/src/kmod); the modules in [modules/](../../modules).

## 1. Y / M / N, like Linux

Every driver has a Kconfig symbol. A `bool` symbol is `y` or `n`; a `tristate` symbol may also be `m`, but only when the global `CONFIG_MODULES` is `y`. With `MODULES` unset the build behaves exactly like the old all-built-in kernel.

```sh
./scripts/menuconfig.sh [--arch x86_64|aarch64]          # TUI, edits ./.config
./scripts/menuconfig.sh defconfig <name|path> [--arch A] # .config from configs/<name>_defconfig
./scripts/menuconfig.sh olddefconfig [--arch A]          # fill symbols added since .config was written
```

Defconfigs live in [configs/](../../configs): `x86_64`, `aarch64`, `x86_64_laptop`, `rpi5`. The Kconfig library is vendored (`scripts/kconfig/kconfiglib.py`); [to-cargo.py](../../scripts/kconfig/to-cargo.py) turns `.config` into the two things the build needs: the kernel's Cargo feature list (`drv-*` features) and `target/kconfig-<arch>/kmod-list`, the dash-named crates to build as modules. [build-all.sh](../../scripts/build-all.sh) calls it on every build, so `.config` is the single switchboard; the existing flags (`--rpi5`, `--nvidia`) feed in as symbol overrides.

**What each value produces.**

- `=y`: the driver crate code is compiled into the kernel, as always.
- `=n`: the driver is not compiled. Code elsewhere in the kernel still calls its entry points (`init`, `shutdown_all`, `kexec_disable`, procfs readers), so a **stub** with the same signatures and empty bodies is compiled instead, from [drivers/src/stubs/](../../drivers/src/stubs) (`nvme.rs`, `e1000e.rs`, `usb_storage.rs`, `virtio_net.rs`, ...). The point of a stub is that no `#[cfg]` has to be sprinkled over every caller.
- `=m`: the kernel gets the **stub** too (the kernel must not contain a second copy of the driver), and `kmod-list` gains the module. After the kernel is linked, `scripts/kmod/kmod-build.sh` builds the module crate under `modules/<name>`, links it into a slot, checks it, and stages it into the initrd (section 2). A name in `kmod-list` with no crate fails the build.

Why Kconfig and not ad-hoc cargo features: dependencies (`VIRTIO_NET depends on NET`) are enforced in one place, a menu shows what exists, and a defconfig is a reviewable text diff of what a board ships.

## 2. How a module is built and linked

A module is a Rust `staticlib` in `modules/<dash-name>/` that depends on `kmod-rt` and invokes `kmod_rt::module! { name, init, ids: [...] }` once. Example, [modules/virtio-rng](../../modules/virtio-rng/src/lib.rs):

```rust
mod kenv { pub use kmod_kapi::{mm, pci, sched}; }
#[path = "../../../drivers/src/virtio_rng.rs"]
mod virtio_rng;
kmod_rt::module! { name: "virtio_rng", init: init,
                   ids: [kmod_rt::pci(0x1af4, 0x1044), kmod_rt::pci(0x1af4, 0x1005)] }
```

**The kenv seam.** Driver source must compile both in the kernel and as a module without a fork. Each driver reaches the kernel through a tiny `crate::kenv` module (`drivers/src/kenv.rs`: `pub use ::mm; ::sched; crate::pci`). In the kernel `kenv` re-exports the real crates; in a module crate the line above re-exports `kmod-kapi` instead, a shim with the same function names whose bodies are `extern "C"` calls into the kapi table. The module `#[path]`-includes the *same* driver file. Why: two copies of a driver rot apart, and the shim keeps a driver honest about which kernel services it uses. A driver that still names `crate::pci` directly, or an arch-specific helper, needs a seam added before it can become a module (this is what i915 is waiting for, section 6).

**Fixed slots in a module window.** Modules are not relocated at load time to wherever memory is free. [lib/kmod-abi](../../lib/kmod-abi/src/lib.rs) defines a module window of `0x1000_0000` (256 MiB) at `0xffff_ffff_9000_0000` on x86-64 and `0xffff_fe00_0000_0000` on AArch64, divided into **1024 slots of 256 KiB**. [modules/SLOTS](../../modules/SLOTS) assigns each module `<name> <first_slot> <nslots>` (hello 0/1, virtio_rng 4/4, e1000e 8/16, nvme 32/8, iwlwifi 96/32, ...; slots 1022-1023 are reserved for ktest). The module is **linked at its slot address** by [scripts/kmod/kmod.ld](../../scripts/kmod/kmod.ld), so the image is position-dependent and needs almost no loader work. Why fixed: the symbol addresses of the kernel are also resolved at link time (below), pointers in module data are final, and a slot overlap is a build error (`kmodpost.py lint`) rather than a runtime surprise. A slot only reserves address space; the loader allocates pages as needed.

**Linked against the exact kernel.** After the kernel is linked, `scripts/kmod/ksyms.py` dumps its exported symbol addresses into a linker script, so the module's calls to `kapi_*` are bound directly to the addresses in *that* kernel binary. Both kernels are built with `--build-id=sha1`; the module header carries the id and `kernel/src/kmod/buildid.rs` refuses a module whose id differs from the running kernel's. Staged files live at `lib/modules/<build-id>/<name>.kmod` plus `modules.alias` and `modules.load`; each kernel variant (standard and direct-boot) has its own directory. Consequence: **a module is not portable across builds**, and the kernel and the initrd must always come from the same build.

**Build guards** ([kmodpost.py](../../scripts/kmod/kmodpost.py), failing the build with `kmodpost: <guard>: <reason>`): the SLOTS registry (overlap, range, every module listed); a dependency allowlist (a module may use `kmod-abi`, `kmod-rt`, `kmod-kapi`, `spin`, `bitflags`, ... but not `mm`, `sched`, `drivers`, `usb`, `kernel`, `vfs` or `boot`); undefined symbols must be `kapi_*`; no kernel-crate symbol may be defined in the module; no SIMD/FP instructions (the kernel is built soft-float); W^X segment shape. Code pages are mapped writable only while loading and are published read+execute afterwards.

**kmod-rt** supplies what a `no_std` staticlib lacks: the `module!` macro (header, id table, entry point), a global allocator over the kapi allocator, `kinfo!`-style logging, `panic` forwarding, and id helpers `pci`, `pci_class`, `usb`, and `of`/`sdio` forms. `owner()` returns the loader-assigned id that tags everything the module registers.

## 3. The kapi export table

The kapi is a table of `extern "C"` functions in [kernel/src/kmod/exports/](../../kernel/src/kmod/exports) (one file per group, assembled by `mod.rs`). **It is the only kernel surface a module can reach**; there is no general symbol export as in Linux. The table is built by the `ksymtab!` macro in `exports/mod.rs`, which counts its own entries at compile time (`NEXPORTS`, over 300; there is no hand-kept count to bump). Groups:

| Group | File | Contents |
|---|---|---|
| core / common | `core_.rs`, `common.rs` | log, panic, allocator (`alloc`/`realloc`/`dealloc`), mutex, semaphore, spinlock, preempt, `msleep`/`udelay`, monotonic time, hrtimers, kthreads, `cmdline`, `copy`, `fw` firmware loading, `proc` entries, `ext_event_stats` |
| PCI / mm / hwrng | `pci.rs` | `pci_find`/config access/BAR mapping, `map_device` (flags: writable, MMIO, WC, UC), `ioremap`, DMA allocation, page alloc, `virt_to_phys` (refuses module addresses), `hwrng_register` (also reseeds the CSPRNG) |
| netdev / irq / wait / pm | `net.rs`, `irq.rs`, `pm.rs` | `netdev_register` (wired or Wi-Fi kind), IRQ and MSI-X request, `tick` callbacks, wait queues, power-management hooks ordered by phase |
| sound | `snd.rs` | `snd_register` with `KSndOps` (playback, optional capture and jack service) feeding the PipeWire server |
| block | `blk.rs` | block-device registration for NVMe and virtio-blk |
| Wi-Fi | `wifi.rs` | radio-class registration; the kernel owns the manager, the module is a radio on the table |
| input | `input.rs` | evdev device registration and event injection (7 entries) |
| USB | `usbfn.rs` | interrupt pipes (`usb_intr_open/poll/out/close`), bulk pipes (`usb_bulk_*`), control and isochronous transfers, class registry (19 `usb_*` entries in all) |
| HCI / Bluetooth | `hci.rs` | HCI transport registration plus `usb_bt_open/poll/send/close` |
| V4L2 / UVC | `v4l2.rs` | camera ops table, frame delivery |
| DRM | `drm.rs` | `KDrmOps`, offset, fence and syncobj exports, `kapi_kms_register`/`kapi_drm_register`, `kapi_kms_register_fake_hpd` (the class API; used by `i915` and `nvidia`) |
| Display helpers | `gfx.rs`, `vgpu.rs`, `v3d.rs` | GPU driver support shared by `i915`/`amdgpu`, the virtio-gpu and V3D operation tables |
| File systems | `fs.rs`, `fsk.rs` | file-system type, block and character device registration, page-cache and name-cache services ([fs-module-abi.md](../design/fs-module-abi.md)) |
| Sensors, power | `thermal.rs`, `powercap.rs`, `msr.rs`, `smn.rs`, `acpi.rs` | thermal zones and hwmon chips, RAPL zones, cross-CPU MSR and AMD SMN reads, ACPI notifications |
| I2C, KVM | `i2c.rs`, `kvm.rs` | adapters and clients; the services `/dev/kvm` needs from the kernel |
| Platform (Pi) | `plat.rs`, `rp1.rs`, `pi5pins.rs`, `dma40.rs` | device-tree claims, RP1, pin mux, DMA channels |
| NVIDIA | `nvrm.rs` | owner-checked work queues, scanout hold, GPU hooks, `kapi_nv_bringup`, `nvrm_state` (gated to the module named `nvidia`) |

**Registration kinds.** Anything a module hands to the kernel is recorded against its owner id with a `RegKind` ([lib/kmod-abi](../../lib/kmod-abi/src/lib.rs)): `KTHREAD`, `NETDEV`, `HWRNG`, `USB_CLASS`, `V4L2`, `IRQ`, `PCI`, `TICK`, `PM`, `SND`, `BLK`, `INPUT`, `DRM` and one for each later class (thermal, I2C, KVM, file systems, …). `RegKind` is a newtype over `u16`, not an `enum`, so an out-of-range value from a buggy module is an error, not undefined behaviour. **Per-owner release:** if a module's `init` fails, the loader walks that owner's registrations (callbacks, IRQs, tick and PM hooks, devices) and removes them before the slot is freed, so a failed load leaves no dangling function pointer into freed pages. This was a review requirement of the wave and has a ktest for every callback kind.

## 4. Loading

**Syscalls.** `init_module(2)` and `finit_module(2)` are implemented ([kernel/src/kmod/sys.rs](../../kernel/src/kmod/sys.rs)): root only (effective uid 0), image at most 16 MiB, rejected with `EPERM` when `kmod=0`. `delete_module(2)` unloads modules that have an `exit` (see "Unloading modules" below). The userland tool [kmodctl](../../userland/kmodctl/kmodctl.c) wraps them: `kmodctl list | load <path> | unload <name> | rmmod <name> | info <path>` (`info` prints a module's header). The Linux tool names are one Rust multi-call binary, [userland/kmodtools](../../userland/kmodtools/src/main.rs) (`kmod`, hardlinked as `modprobe`, `rmmod`, `insmod`, `lsmod`, `modinfo`, `depmod` in `/bin` and `/usr/sbin`): `modprobe [-r] [-n] [-q] [-v] [-a] <name|path|modalias>` (names are `-`/`_` insensitive; a modalias such as `pci:v000010ECd00008168...`, `usb:v..p..`, `of:N*T*C<compat>`, `fs-<type>` resolves through `modules.alias`; `modules.softdep` modules load first and are removed by `-r` when no other loaded module has them; `modprobe.d` files (alias, options, install, remove, blacklist, softdep lines, [lib/modconf](../../lib/modconf/src/lib.rs)) and `modprobe.blacklist=` are honoured, `-C`, `-c`, `-i`, `-b`, `-D`, `-R` and `--first-time` work as in kmod; options lines and arguments go to the module as parameters), `rmmod [-f] [-w] <name>`, `insmod <path> [params]`, `lsmod` (the `/proc/modules` columns in lsmod layout), `modinfo [-F field] <name|path>` (filename, name, alias as modalias, depends, softdep, abi, machine, buildid); `depmod` is a no-op (there is no `modules.dep`). The tools are not in `/sbin`: the image has none. The kernel's own autoload reads `modprobe.d` only with `kmod.helper=1` (see "The modprobe helper"); otherwise use `modules.blacklist=` or `modprobe.blacklist=`. Test: the `kmodsuite` suite.

**Parameters.** The third argument of `init_module(2)` / second of `finit_module(2)` is `name=value name2 ...` (at most 4095 bytes; a name alone is `1`; [kmod_abi::params](../../lib/kmod-abi/src/params.rs)). Drivers read their settings as `<module>.<name>=<value>` words of the command line, so this load of the module sees a command line of its own (`KmodCtx.cmdline`, `kapi_cmdline`): the kernel's without the words the parameters replace, and then the parameters. `/sys/module/<module>/parameters` shows them. A value with white space, control or non-ASCII characters is `EINVAL`; a name the module does not know has no effect; secrets (`psk`, `password`, ...) are dropped with a log line. Settings whose prefix is not the module's name (`rapl.sim`, `wifi.*`) can only be given on the kernel command line.

**`/proc/modules`**: one line per module, `<name> <size> <regs> - <Live|Failed|Loading> 0x<base>`, where `regs` counts its registrations.

**Command-line policy** ([autoload.rs](../../kernel/src/kmod/autoload.rs)):

- `kmod=0` disables the window and all loading (and the USB module hook). If the initrd's `modules.load` lists modules anyway, the kernel logs an error instead of silently running without drivers.
- `modules.load=a,b,c` replaces the initrd's `modules.load` list for this boot.
- `modules.blacklist=a,b` (also `modprobe.blacklist=`) refuses those names for the early list and for alias autoload (a file-system type's name works too). An explicit `kmodctl load` (finit_module/init_module as root) is still allowed, so a blacklisted driver can be brought up late.
- `kmod.helper=1` (off by default) lets the kernel ask `modprobe` for modules once the real root is mounted.

**`modules.alias` and autoload.** `kmod-build.sh` writes `lib/modules/<build-id>/modules.alias` from each module's id table. Line forms (parsed by `kmod_abi::alias`, `*` = any):

```
pci  <vendor> <device> <module>
pci  <vendor> <device> <class6> <mask6> <module>     # pci-class match
usb  <vid> <pid> <class> <subclass> <proto|*> <module>
of   <compatible> <module>                            # device-tree compatible
sdio <vendor> <device|*> <module>
```

When bus enumeration finds a device that no built-in driver claims, the kernel matches it against the aliases and loads the named module from the initrd (**enumerate-time autoload**): PCI during the scan, USB at device enumeration, `of:` through the platform registry in `drivers/src/platform.rs`. `sdio` lines are parsed and can be matched (`match_sdio`), but nothing asks for them: the kernel does not enumerate SDIO. The only SDIO host in use, `sdio2` of the Raspberry Pi 5, is part of the `brcmf` driver, which would have to be loaded before its own alias could be looked up. `brcmf` therefore loads by its device-tree alias, `brcm,bcm4329-fmac`, which the board code announces at boot. The loaded module's own probe then binds. Why aliases instead of a hardcoded table: adding a device id is then a module-side change only.

### The modprobe helper

With `kmod.helper=1` the kernel's own requests go through the modprobe program, as on Linux, so that `/etc/modprobe.d` (`options`, `blacklist`, `alias`, `install`) counts for them. It starts with init's `pivot_root`; everything before it (PCI, device tree, USB devices present at boot, the root file system) is loaded directly and obeys the command line only. Code: [kernel/src/kmod/helper.rs](../../kernel/src/kmod/helper.rs), [sched/src/helper.rs](../../sched/src/helper.rs).

- **Requests.** `mount` of an unknown type: `fs-<type>`; open of a character node without a driver: `char-major-<M>-<m>`; a USB interface without a driver: its `usb:` modalias; a device-tree device that is announced after the start: `of:N*T*C<compatible>`. `mount` asks before it holds the mount point, so a rename there does not wait for modprobe. The kernel runs `<path> -q -- <alias>`, waits for the end and looks again. modprobe can succeed without loading anything (a blacklisted alias).
- **`/proc/sys/kernel/modprobe`** is the path, `/usr/sbin/modprobe` at first. Only root of the initial user namespace with `CAP_SYS_MODULE` writes it. Empty: the kernel loads nothing by itself.
- **What runs.** A new task, not a fork of the caller: root, all capabilities, initial namespaces, default limits, cwd `/`, descriptors 0-2 on `/dev/null`, environment `HOME=/ TERM=linux PATH=/sbin:/usr/sbin:/bin:/usr/bin`.
- **Limits.** 50 requests at once; a further one waits up to 5 s and fails. A request waits at most 30 s (for USB the thread below waits on). A caller that stops waiting (time, kill) leaves the helper running, and the helper keeps its place among the 50 until it ends. Requests that come from a helper's own children may nest four deep.
- **Fallback.** Only if the program file itself does not exist the kernel loads the module directly, without `modprobe.d`, and logs it. A program that is there and does not get to run (no permission, its interpreter is missing, no memory, a signal) loads nothing, as does a helper that cannot be started: a `blacklist` or `install` line is not passed by. If it ran and failed or refused, that is the answer.
- **USB.** The hot-plug scan does not wait. A thread of its own asks for the modules of a device's interfaces while the device is configured; the function is kept from the catch-all drivers (usbfs) until the helpers have ended, and goes to the specific driver when its module registers it. After 180 s it goes to any driver that wants it, also when a helper (an `install` line that does not end) still runs. If no driver wants it then, it is dropped: a module that is loaded later gets the device only after a replug. There is one request at a time for devices with the same ids and interfaces: one that is plugged in again joins it, and after the 180 s starts no other and waits for none.
- An open of a node that no driver claims starts a process each time, also for an unprivileged user who may open the node (as on Linux).

**Initrd modules and the early list.** The initrd carries `lib/modules/<build-id>/*.kmod`. [modules/BOOT](../../modules/BOOT) lists boot-critical modules loaded first, in file order (no sorting): `virtio_blk`, `nvme`, `usb_storage`, `sdhci`, `virtio_gpu`. `virtio_blk` is first on purpose, because the positional-root rule names the first block device. Only names built `=m` are used; a BOOT name with no crate fails the build (`bidcheck bootcheck`).

## 5. A root disk on a module

The root file system is mounted from a block device, so it looks like a chicken-and-egg problem for a block driver to be a module. It is not, because of how the initrd travels:

- On x86-64 (and the USB-stick image) **Limine** reads the initrd file from the boot partition into RAM as a boot module, next to the kernel. On the Raspberry Pi 5 the firmware does the same: `config.txt` has `initramfs initrd.cpio 0x10000000`.
- The kernel's **built-in cpio reader** unpacks `lib/modules/<build-id>/` from that RAM image (`extract_binary_from_initrd` in [kernel/src/init.rs](../../kernel/src/init.rs)); no driver is needed to read it.
- It loads the BOOT list (`virtio_blk`, `nvme`, `usb_storage`), those drivers register their block devices, and the usual root wait finds the disk.

So NVMe, virtio-blk and USB mass storage can be `=m`, and SDHCI (`modules/sdhci`, in BOOT) as well. Two rules fall out. The kernel and initrd must be from the **same build** (the build-id directory name is the lookup key; a mismatched initrd simply has no matching directory and the root never appears). And the **root wait** is a timing risk: the module path adds load time and, for USB, device enumeration before root is visible; the wait bounds exist but were tuned for built-in drivers.

**Caution, not a technical need:** the shipped configs keep root drivers `=y`. The root-on-module evidence is QEMU only (virtio-blk through `kexecblktest`; NVMe and USB-root `=m` paths are exercised less), and a failure there means a machine that cannot boot, so the default stays conservative until real hardware has done it.

## 6. Which drivers are modules

Tristate symbols and their module (default `y` unless noted; slot numbers in [modules/SLOTS](../../modules/SLOTS)):

| Kconfig | Module dir | Binds / registers |
|---|---|---|
| `KMOD_HELLO` | `hello` | test module, `of:` alias `leandros,test`; default `n` |
| `VIRTIO_RNG` | `virtio-rng` | PCI 1af4:1044/1005, `hwrng_register` |
| `VIRTIO_NET` | `virtio-net` | netdev; MSI-X on x86, INTx on AArch64 |
| `VIRTIO_SND` | `virtio-snd` | sound kapi |
| `VIRTIO_GPU` | `virtio-gpu` | PCI 1af4:1050, in BOOT; default `y`, `=m` only via `configs/vgpumod.config`. The kernel keeps DRM/KMS and the console behind `drivers::vgpu` and reaches the device through the `KVirtioGpuOps` table the module registers (`kapi_vgpu_register`, before it probes the device; `kapi_vgpu_ready` after). x86 reuses the GOP surface (RAM-backed, `kapi_console_fb_attach`); aarch64 programs its own scanout and attaches it (`[VGPU] console attached WxH`). No `exit`: `rmmod` is EBUSY. Under `=m` the loader-side guard is `kapi_vgpu_register` returning null in a kernel that has the driver built in |
| `HDA` | `hda` | Intel HD Audio, playback + capture + jack |
| `E1000E` | `e1000e` | netdev, irq, wait, pm |
| `ENA` | `ena` | netdev, MSI-X, pm; PCI 1d0f:ec20/ec21/0ec2/1ec2 |
| `R8169` | `r8169` | netdev, MSI, firmware request, pm; PCI 10ec:8168/8161/8136/8169/8167/8125 |
| `I915` | `i915` | DRM/KMS tables, backlight, pm; PCI alias `8086:* class 030000` |
| `AMDGPU` | `amdgpu` | fake amdgpu uapi backend (`amdgpu.fake=1`) via `kapi_drm_register`, `kapi_syncobj_create`, `kapi_uapi_active`; PCI alias `1002:* class 030000`; permanent once registered; default `y` (`configs/amdgpumod.config` = `m`) |
| `NVIDIA` | `nvidia` | DRM/KMS and GPU uapi backends, PCI alias `10de:* class 03xxxx`; x86_64, default `n` |
| `USB_VIDEO_CLASS` | `uvc` | v4l2 camera, USB ctrl/isoch pipes |
| `NVME` | `nvme` | block kapi, in BOOT |
| `VIRTIO_BLK` | `virtio-blk` | block kapi, first in BOOT |
| `VIRTIO_KEYBOARD` | `virtio-keyboard` | input kapi |
| `IWLWIFI` | `iwlwifi` | Wi-Fi radio class, PCI |
| `USB_HID` | `usb-hid` | boot keyboards/mice via `usb 03 01 01/02` aliases, interrupt pipe, per-device evdev nodes |
| `USB_STORAGE` | `usb-storage` | USB bulk pipes, block kapi, in BOOT |
| `BT` | `bt` | HCI over USB (Intel), `usb_bt_*` pipes |
| `SDHCI` | `sdhci` | SD/eMMC host, block kapi, `of:` aliases `brcm,bcm2712-sdhci` and `brcm,bcm2711-emmc2`, in BOOT; same names as built in: `vdb` root volume (fixed 256 GiB capacity), `vdc` boot FAT, `mmcblk0` whole card, `/proc/leandros_sd` |
| `MT7921` | `mt7921` | Wi-Fi radio class, PCI; module only, default `n` |
| `MACB` | `macb` | Pi 5 Ethernet |
| `I2C_I801` | `i2c-i801` | Intel SMBus host ([i2c.md](i2c.md)); default `m` |
| `ACPI_THERMAL`, `BCM2711_THERMAL`, `SENSORS_CORETEMP`, `SENSORS_K10TEMP`, `INTEL_PCH_THERMAL` | `acpi-thermal`, `bcm2711-thermal`, `coretemp`, `k10temp`, `intel-pch-thermal` | temperature sensors, registered with the `THERMAL` core |
| `INTEL_RAPL` | `intel-rapl` | power zones under `/sys/class/powercap` |
| `XFS_FS`, `FAT_FS`, `FUSE_FS`, `OVERLAY_FS` | `xfs`, `fat`, `fuse`, `overlay` | file systems, below |
| `USB_DEVIO` | `usbfs` | `/dev/bus/usb`, below; default `n` |

**Y-only (bool) drivers:** the platform pieces (RP1, bcm2712 blocks, PSMOUSE, I2C-HID, ...). `RPI_HEVC` is tristate and defaults to `n` (see the next paragraph).

**`I915` (tristate).** `modules/i915` compiles the same `drivers/src/i915/mod.rs` as the built-in over a module-side `kenv`. The KMS and DRM uapi tables the driver registers are handed to the kernel as `extern "C"` tables (`kapi_kms_register`, `kapi_drm_register`), the backlight and power hooks go through `kapi_backlight_register` and `kapi_pm_register2`, and the DRM/KMS shims live in the shared `lib/kmod-gpu` crate (driver-specific uapi calls behind `set_hooks`), which `nvidia` reuses. Those tables cannot be unregistered, so the module is permanent once anything is registered: `init` returns -19 only before the first registration (`i915.off=1`, no Intel display function, a function the driver does not know), then always 0. It autoloads by the PCI alias `8086:* class 030000`.

**`VIRTIO_BLK` and `VIRTIO_KEYBOARD`** also build as modules (kmodcrates), which needed the `kapi_softlockup_touch` export and shims for `preempt_enable`, `note_virtio_node` and `IoMutex::lock` in `kmod-kapi`.

**`NVIDIA` is a tristate** since the six-step NVIDIA lane (seam, hooks, kapi, shared GPU shims, build, module); see [NVIDIA (OpenRM) as nvidia.kmod](#nvidia-openrm-as-nvidiakmod) below. The earlier analysis (why it stayed `bool`: OpenRM calling `sched`/`mm`/`drivers` internals and Rust-ABI backend tables with no unregister) is what the seam work answered: `drivers/nvidia` now reaches the kernel only through `crate::kenv` (`scripts/nvidia/seamcheck.sh` proves it), late-start and kexec-unload registries (`drivers::gpu_hooks`) replace direct calls, and the module is unloadable only while no GPU registered DRM/KMS.

**`WIFI_STACK` (tristate, no default: selected by the Wi-Fi drivers, so any built-in driver or `WIFI_SIM=y` keeps it `=y`; `=m` only with every Wi-Fi driver `=m`/`=n`):** `modules/wifi-stack` (slot 464/16) includes `wifi_mgr`, `wifi_class`, `wifi_pref`, `wifi_wrongkey` (+ `wifi_radio/frame/ht/crypto/pure`) over kmod-kapi (`kenv::sched`, `wifi_api` shim). The kernel keeps `wifi_api` (netctl registry/event sink/profiles). `=y`: direct calls, unchanged. `=m`: `drivers/src/wifi_shim.rs` forwards `kapi_wifi_register`, the netif attach/detach and `/proc/net/wifi` through the `KWifiClassOps` table the module registers with `kapi_wifi_class_register` (-19 until loaded), and wraps each module-side manager (`KWifiBackendOps`, plain repr(C) callbacks + `KWifiCmd`, no `dyn` across) in a `WifiBackend` for netctl; events return through `kapi_wifi_emit`, profiles are copied out by `kapi_wifi_profiles` (encoded slot entries). Driver modules (iwlwifi, brcmf, mt7921) declare `[package.metadata.kmod] softdep = ["wifi_stack"]`. Permanent: no `exit`. Self-test: `wifi_stack.selftest=1` (mock radio through the whole path). Fragment: `configs/wifimod.config` (`fleet run --kcfg wifimod`); suite `wifimod`. Real iwlwifi/brcmf `=m` over `STACK=m` is untested on hardware.

**`KVM` (tristate, default `n`; `x86_64_defconfig` keeps `=y`):** `modules/kvm` (slot 504/4, image about 0.15 MiB) compiles the unchanged `/dev/kvm` body (`kernel/src/kvm`, `#[path]`) over its own `kenv.rs` (every body-to-kernel service is a `kapi_kvm_*` call; the aarch64 vGIC accessors are a module copy of `arch/aarch64/src/kvm/vgic_hw.rs`). The kernel keeps the host substrate (`KVM_HOST`: aarch64 EL2/VHE entry, vectors, world switch, x86 VMRUN) and the facade `kernel/src/kvm_slot.rs`; `kapi_kvm_register` runs the body's `init` and publishes the `KKvmOps` table only when it succeeded. The kernel's hooks enter the module under its own generation (`sched::kmodgen::Entered`, as `Gate::call` and the virtio-gpu table do), also when another module's code led there. Permanent (no `exit`, `rmmod kvm` is refused). `char 10 232` autoloads on the first open of `/dev/kvm`; the `devnode kvm 10 232 0666` row makes the node exist at boot (same owner/mode as the built-in node). The pure types both sides share (x86 `HwVcpu`/`HostCaps`/`RunOut`, aarch64 `VcpuHw`) live in the `kvm` crate. `=m` only via `configs/kvmmod.config` (`fleet run --kcfg kvmmod`); `kvm.srso=` and the other `kvm.*` knobs are read through `kapi_cmdline`.
**`RPI_HEVC` (tristate, Pi 5 only, default `n`; `rpi5_defconfig` keeps `=y`):** `modules/rpi-hevc` (slot 360/16, image about 0.4 MiB, SLOTS reservation unchanged; the 3.3 MiB stress clips are only built in with the `rpi-hevc-stress` feature, on for =y, so `hevc.test=stress` on the module answers "stress clips not built in") includes `drivers/src/rpi_hevc/*` (hardware core, stateless session, selftest) over `kenv::hevc` (kmod-kapi). The V4L2 glue (`kernel/src/v4l2/hevc.rs`, `hevc_stateful.rs`, the m2m framework and the /dev/video19-20 + /dev/media2 nodes) stays in the kernel and calls the core through `kernel/src/v4l2/hevc_core.rs`: `=y` forwards directly to `drivers::rpi_hevc`, `=m` goes through the 6-call `KHevcOps` table (`drivers/src/hevc_ops_abi.rs`) that the module registers with `kapi_hevc_register`. Shared data types (`rpi_hevc/api.rs`: `DmaBuf`, `PicBufs`, `Core`, `FrameIn`, `Out`, `RunError`) are compiled into both sides from the same source. The nodes exist from boot; until the module is loaded `open` fails with ENODEV. The kernel announces the board compatible `leandros,rpi5-hevc-dec`, so the module's `of:` alias autoloads it (`/proc/modules` lists `rpi_hevc Live`); `hevc.probe=1` / `hevc.test=N` run from the module's init. Permanent: no `exit`. Config fragment: `configs/hevcmod.config` (`fleet run --kcfg hevcmod`, on top of `rpi5_defconfig`).

**`V3D` (tristate, Pi 5 only):** `modules/v3d` includes `drivers/src/v3d/*` (power, MMU, queue, IRQ, selftests, ioctl ops). Core DRM keeps the BO table, VA allocator, PRIME and syncobjs and reaches the driver through the `KV3dOps` table (`drivers/src/v3d_class.rs`); the module registers it with `kapi_v3d_register`, claims `of brcm,2712-v3d`, and gets the SPI, MMIO, mailbox and queue-wait services from `kapi_*` (`kapi_irq_request_spi`, `kapi_irq_line_state`, `kapi_v3d_queue_wait`, `kapi_v3d_bo_hold/_fence`). The scanout sink (`v3d_scanout`) stays in the kernel in all three modes. `=y` links the driver in and registers the same table statically; `=n` leaves the stub path (no `v3d_real`, no `ClQueue` in the kernel). The module is permanently resident (`RegKind::V3D` is busy forever), so `kmodctl unload v3d` refuses; `modules.blacklist=v3d` plus a late `kmodctl load v3d` brings card0 up after boot. Success shows `[v3d] mmu irq mode=irq` (`poll` means the SPI export is wrong) and `/proc/modules` lists `v3d Live`.

**`THERMAL` (tristate, default `y`) and `THERMAL_SIM` (tristate, default `n`, tests only):** `modules/thermal` (slots 508-509) is the thermal/hwmon core (`drivers/src/thermal_core`: registry, 250 ms cache, thermal_hwmon bridge, emul_temp, sysfs text); `modules/thermal-sim` (slot 510) is a hardware-free provider (`thermal_sim`, zone `thermal-sim` + chip `simtemp`). The seam (`drivers/src/thermal_shim.rs`, `kapi_thermal_*` / `kapi_hwmon_*`, `servers/sysfs/src/thermal.rs`) is always built in and serves `/sys/class/{thermal,hwmon}` and `/sys/devices/virtual/{thermal,hwmon}`. The core is permanent once loaded (`rmmod thermal` is EBUSY); providers unload. Load the core first (`kmodctl load thermal`), then `thermal_sim`; `configs/thermsim.config` builds both in, `configs/thermmod.config` as modules (`thermal.sim=1` announces the simulator for alias autoload). Provider ABI: `lib/kmod-abi/src/thermal.rs`.

**`HDMI_AUDIO` (tristate, Pi 5 only):** `modules/hdmi-audio` includes `drivers/src/hdmi_audio/mod.rs` and reaches the hardware through `kenv::hdmi` (dma40 kapi, `hdmi_sink_info`, `iounmap`, `dma_sync`, `serror_checkpoint`). The built-in `kenv::hdmi` lives in `drivers/src/kenv.rs`. The boot probe (`hdmi_probe`) always stays in the kernel; `drivers::hdmi_plat` holds the OF compatible `leandros,pi5-hdmi-audio`, the built-in claimer and `announce()`. `KHdmiSink` gained a `d0` field (ABI: same size class, export fills it; NEXPORTS unchanged). The module's `PROBE_/PORT_/SINK_` literals are pinned to `hdmi_probe` by const asserts in `kernel/src/kmod/exports/dma40.rs`. The module's init returns -19 when the sink state is NOT_RUN (virt).

**`BRCMF` (tristate, Pi 5 only):** `modules/brcmf` path-includes `drivers/src/brcmf/*` and `brcmf_boot.rs` over a module-side `kenv` (SDIO2 pin mux and WL_REG_ON through `kapi_pi5_pins`, which answers only to a module named `brcmf`; board MAC through `kapi_board_mac`; the quiesce hook through `kapi_pm_register2`, phase WIFI). Alias `of brcm,bcm4329-fmac`. `init` returns -19 when `kapi_soc_stepping()` reports not a BCM2712 (no pin is touched); otherwise it registers the `wifi` netif and spawns a kthread that runs `sdio_host::boot_probe` then `brcmf_boot::start`. `BRCMF` still selects `WIFI_STACK`, which rounds to y. Trial build: `printf 'CONFIG_MODULES=y\nCONFIG_BRCMF=m\n' > .config; ./scripts/build-all.sh --rpi5; rm .config`.


## 7. What a module cannot do, and why

- **Tied to one kernel build.** Build-id lock and addresses linked into the image (section 2). You cannot copy a `.kmod` from another kernel, or update the kernel and keep the old initrd.
- **Slot limits.** A module must fit its SLOTS allocation (e.g. 8 x 256 KiB for nvme). Growing a driver may mean a new SLOTS line (check the file's "next free" comment).
- **Only the kapi is reachable.** A driver that needs a kernel facility not in the exports needs a new export, and an exported function becomes ABI the module crates compile against (`KMOD_ABI_VERSION = 2`).
- **Unload only with an `exit`.** A module without one (see "Unloading modules") cannot be removed; a module that registered a thread, IRQ or device cannot be torn down safely. A failed `init` is the only path that releases a slot. For example, with a radio present the iwlwifi radio thread pins the module, so unloading it would only ever be clean with no device.
- **Crash-time and boot-critical paths stay in the kernel.** Panic output, the persistent kernel log, kexec's device quiesce, and the console cannot depend on a loadable driver. Where such a hook is needed from a module (shutdown, suspend, kexec quiesce), it is registered through the kapi power-management table and ordered by phase.
- **Per-driver reductions**, to keep the first versions simple:
  - `usb-storage` is a *lean* variant: no `IoWindow` (atomic-context I/O), no `usbms.*` latency knobs, no hungtask `inflight`/lock-owner reporting, no iostat counters, no background poll for not-yet-ready LUNs (it waits 3 s for ready, then declines the interface). USB root on `=m` is untested. No shipped configuration uses it (every defconfig has `USB_STORAGE=y` and `MODULES` off). It gives the kernel the handle of its interface (`KBlkDesc::usb_handle`), so its disks have the same place in `/sys/devices` as those of the built-in driver.
  - `usb-hid` binds only boot-protocol keyboards and mice, names devices generically (not by product string), and the `=y` HID class path in xhci enumeration is unchanged.
  - `bt` supports the USB transport only; detach is passive (the pump sees `Gone` on its next poll and marks `/dev/hci0` dead); a probe on a device without a complete HCI interface returns `-19` and the kernel keeps the interface.
  - `virtio-net` as a module reports `rx_irq_count` as 0 in `/proc/net` (the counter reads the stub).
  - `iwlwifi` keeps a module-local copy of the Wi-Fi gk counters; `/proc/net/wifi` shows the radio from the registry plus gk lines through netif info only.

## NVIDIA (OpenRM) as nvidia.kmod

`NVIDIA` is a `tristate` (x86_64 only, default `n` in every defconfig; the laptop and Pi configs stay `n`). Both `y` and `m` need NVIDIA's `libnvrm.a` from `ports/openrm/build.sh` (`build-all.sh` fetches and builds it when `NVIDIA` is not `n`).

- **`=y`** (or `build-all.sh --nvidia`, unchanged): OpenRM is linked into the kernel (Cargo feature `nvidia`), `nvidia_rm::init` runs at boot. `--nvidia` wins over a `.config` with `NVIDIA=m`.
- **`=m`**: `CONFIG_MODULES=y` + `CONFIG_NVIDIA=m` in `.config`, then `./scripts/build-all.sh --arch x86_64`. `to-cargo.py` puts `nvidia` on the module list (and `mod-nvidia` on the kernel feature list, the kmodnet pattern); `kmod-build.sh` links `modules/nvidia` with `libnvrm.a` (`modules/nvidia/link-extra`) into `nvidia.kmod` (about 10.3 MiB, slots 384-447) and stages it with the GSP firmware. Without `libnvrm.a` the module is skipped with a message, not an error (`KMOD_EXTRA=all` skips it unless `KMOD_OPENRM=1`).
- **Load.** The alias `pci 10de * class 03xxxx` autoloads it for any NVIDIA display or 3D function; `kmodctl load nvidia` loads it by hand. `init` answers `ENODEV` (-19, nothing registered, no Zombie, repeatable) when there is no NVIDIA display function, unless `nvrm.testdev=VVVV:DDDD` names a present PCI function (QEMU `-device edu` = `1234:11e8`) or `nvrm.selftest=abi` asks for the device-independent self-test. The `nvrm.*` options are the same as for `=y` (`nvrm.start=1` brings a real GPU up). On a module loaded after boot the `[nvrm]` thread starts at once (the late-start hook runs on registration, so the module arms its hooks only after `init` has queued its work).
- **Unload.** Without a GPU registered (testdev, ABI self-test, detection only) `rmmod nvidia` works: `exit` waits for the `[nvrm]` thread, calls `rm_shutdown_rm` (frees the RM heap) and drops the private work queue; the kernel releases the owner-tagged rest (work queues, late-start/kexec hooks, scanout hold, IRQs, DMA records). Once a GPU brought up DRM/KMS the registry answers `EAGAIN` ("display in use"), as for i915: the module is then permanent until reboot.
- **Kapi additions of this lane**: `kapi_tsc_khz` (read-only, the TSC rate behind `os_get_cpu_frequency`), `kapi_msi_set_masked(owner, key, masked)` (per-vector MSI mask of a vector the caller holds: 1 done, 0 no per-vector mask, -1 not the owner's), and the existing `kapi_cpu_id` for the CPU number. `kapi_page_free`/`kapi_page_free_pinned` now take back exactly the freed range from the module's DMA records, so a block freed in other pieces than it was allocated in no longer shows up as "DMA pages owned" at exit.
- **Test.** `runtests --suite nvmod` (`.claude/skills/run-leandros/nvmodtest.py`): private `NVIDIA=m` variant; (a) no GPU: `kmodctl load nvidia` = ENODEV x3; (b) `-device edu` + `nvrm.testdev=1234:11e8`: Live, `testdev: 41 pass, 0 fail` (39 + 2 firmware fails where no GSP image is staged), unload and reload x3, registrations back to 0, no DMA pages left. Skipped (exit 0, "skipped" message) without `libnvrm.a`. `kmodsuitetest.py` adds a load-only `nvidia` smoke when `libnvrm.a` is present.
- **Not verified on hardware** (RTX 3070 PC deferred): GSP INIT_DONE with firmware via `kapi_fw` from a module, the CE self-test, NVK, DRM/KMS registration and the EBUSY unload with nvidia.kmod loaded.

## xfs as xfs.kmod

`XFS_FS` is a `tristate` (default `y` everywhere). `CONFIG_MODULES=y` + `CONFIG_XFS_FS=m` builds `modules/xfs` (slots 448-455) from the same `servers/xfs` crate as the built-in server, with its `kenv.rs` seam over the `kapi_fs_*` / `kapi_blk_raw_read` group (see [fs-module-abi.md](../design/fs-module-abi.md)). `mount -t xfs` autoloads it through the `fs xfs xfs` alias; `rmmod xfs` is EAGAIN while a volume is mounted; `modules.blacklist=xfs` makes the mount ENODEV. The `xfs.*` kernel command-line knobs work for both builds. Test: `runtests --suite fsmod`; farm kernel variant: `fleet run --kcfg xfsmod` (`configs/xfsmod.config`).


## FAT as fat.kmod

`FAT_FS` is a `tristate` (default `y`). `CONFIG_MODULES=y` + `CONFIG_FAT_FS=m` builds `modules/fat` from the same `servers/fat` crate as the built-in server, with its `kenv.rs` seam over the `kapi_*` calls. One module registers both `vfat` and `exfat` (aliases `fs vfat` and `fs exfat`), so `mount -t vfat` and `mount -t exfat` autoload it; `rmmod fat` is EAGAIN while a volume is mounted. Both types are `RDONLY_ONLY | RW` (`KFST_RW`): a read-write mount request answers `EROFS` unless the kernel command line has `fat.rw=1` (`<type>.rw=1` for other types). With it, `get_tree` sees `KFsCtx::rdonly` 0 for a mount that asks to write, takes the device's write fence (`kapi_blk_fence_own`) and writes with the fence's id (`kapi_blk_write`); memory under the mount's lock comes from a `kapi_nofail_*` pool, writes go into the page cache through `kapi_serve_write_cached`. Test: `runtests --suite fatmod` (private `=m` build, as `fsmod`); `scripts/kmod/kmodpost.py` allows the `fat-server` and `fat-core` crates as module dependencies.

## ext4 as ext4.kmod

`EXT4_FS` is a `tristate` (default `y`). `CONFIG_MODULES=y` + `CONFIG_EXT4_FS=m` builds `modules/ext4` (slots 524-531) from the same `servers/ext4` crate as the built-in server, with the same small `kenv.rs` seam as FAT. One module registers `ext4`, `ext3` and `ext2` (aliases `fs ext4`, `fs ext3`, `fs ext2`), all `RDONLY_ONLY` (`ext4.rw=1` needs the built-in server); `rmmod ext4` is EAGAIN while a volume is mounted. Test: `runtests --suite ext4mod`.

## f2fs as f2fs.kmod

`F2FS_FS` is a `tristate` (default `y`). `CONFIG_MODULES=y` + `CONFIG_F2FS_FS=m` builds `modules/f2fs` (slots 546-561) from the same `servers/f2fs` crate as the built-in server; `kenv.rs` chooses between the kernel crates and `kenv_mod.rs`, which is the same names over the `kapi_*` calls. With `=y` those names are plain re-exports: nothing is called indirectly that was not before.

- `mount -t f2fs` autoloads it (`fs f2fs`), read-write without a switch. This also works for the root: `init` mounts `/dev/root` from the initrd, where the module lies. `rmmod f2fs` is EAGAIN while a volume is mounted, so a system whose root is f2fs never unloads it.
- The volumes are ordinary mounts of the generic path (`kernel/src/fstype.rs`), like those of xfs: further mounts of a device show the same instance, and shutdown makes them read-only one after the other.
- Other than built in: `/sys/fs/f2fs`, `/proc/f2fsstat` and the f2fs lines of `iostat=` are missing; a volume that was mounted read-only cannot be remounted read-write (EROFS; one that a remount made read-only can); a volume that was remounted read-only keeps the write fence of its device until the unmount; data goes through the page cache one copy more (no zero-copy direct I/O).
- An SD card behind `sdhci` has no raw access for modules, so its volumes need `F2FS_FS=y`.

Test: `runtests --suite f2fsmod`; farm kernel variant: `fleet run --kcfg f2fsmod` (`configs/f2fsmod.config`).

## Unloading modules

`rmmod <name>` or `kmodctl rmmod <name>` (root only; `delete_module(2)`). The kernel closes the module's upper gate and drains calls into it, checks for users, unbinds its devices, runs the module's `unload_quiesce` power-management hooks, quiesces PCI/IRQ/hrtimer/kthread registrations, closes the lower gate, runs the module's `exit`, then frees the slot and unmaps the image. `kmodctl load` of the same file afterwards starts a fresh generation.

**The order matters.** `sys_delete_module` ([kernel/src/kmod/sys.rs](../../kernel/src/kmod/sys.rs)) runs: (1) refuse with `EBUSY` if the module is not unloadable or has no `exit`; (2) the busy check with the gate still open, so a refusal disturbs nothing; (3) close and drain the *upper* gate (2 s) and re-judge busy against the quiescent edge (D9); (4) `unbind_upper`, which removes the module's netifs (the net daemon tears their stacks down before it returns); (5) set `stopping` so the driver thread sees `should_stop`; (6) **`pm_unload_quiesce`**: the `unload_quiesce` hooks of the module's registered `ModPm` tables, *while bus mastering and MSI are still on*; (7) `quiesce_pci`, which turns INTx, MSI/MSI-X and bus mastering off; (8) close and drain the *lower* gate (5 s); (9) `exit` on its own `kmod-exit` kernel thread with a 5 s budget; (10) revoke what the kernel can take back, free the pages, one range unmap with a TLB-shootdown acknowledgement (frames are leaked, not freed, if a CPU did not ack).

**Why `unload_quiesce` is its own hook.** Step 7 makes the device inert, so anything `exit` then sends to it cannot complete. The first nvme `exit` deleted its queues and ran `CC.SHN` after `quiesce_pci` had cleared BME and MSI: no completion could be written, each admin command waited out its 10 s timeout, the 5 s exit budget ended in a Zombie and the next `rmmod` answered `EBUSY` (lane kmodbusy, `df90d2d3`). A driver that must stop its DMA engine in order (RX/TX off, ring flush, MAC reset, controller shutdown) registers `unload_quiesce` in its `KPmOps`; it is distinct from `shutdown` (the reboot hook), and a module without one simply skips the step.

- **EAGAIN.** Returned, with the module left fully live, when something holds it. The pins are:
  - an open fd on the disk or on any of its partitions (`/dev/sdX`, `/dev/sdXN`, `/dev/vdX`): the VFS (`vfs_server::block_family_busy`) matches the disk's registry slot plus every `Backing::Part` of it by index (BLKPG-created partitions included), scans every process's fd table under the scan gate and the SCM_RIGHTS in-flight count, and also refuses while a loop is bound directly to the disk or a partition ("loop device bound"). An fd that escapes sees EIO (-5), or ENXIO (-6) once the slot is retired, not ENODEV; an fd opened between the pre-check and the post-drain check sees a transient EIO while the gate is closed even if the unload is then refused. This also covers a userspace filesystem server or tool (mkfs, a loop or GPT editor) that holds the node open;
  - a mount whose device is the disk or a partition (`busy: mounted`), and a mount in progress (`busy: mounting`);
  - an open V4L2 capture device. There is one node, `/dev/video0`, and any open of it pins the camera's module;
  - DRM/KMS (always busy: the display is active);
  - another module that depends on it.

  input, hwrng and USB class objects do not pin: they detach. A netdev is unregistered (a generation/live slot pair, the net server's stack for it torn down, `DELLINK`/`DELADDR` sent, the interface name free for the next load); the earlier "detached, rebindable" state is gone, so the interface is gone after `rmmod` and a reload registers a new one rather than rebinding the old. A V3D module is pinned (`gpu in use`) like DRM/KMS. The check runs before the upper gate closes (fast refusal, no disturbance) and again after the Upper drain (D9), so a pin taken while the gate was closing is still seen. A refused unload reopens the gate and the module keeps working (the open fd still reads). Unload after `umount`/`close` succeeds. A block fd opened in the instant between the second check and the module's removal is not pinned: its I/O fails because the disk is gone, and it never reaches freed module code.
- **ENOENT / EPERM.** ENOENT for a name not loaded (or a module with no `exit`); EPERM for non-root.
- **Zombie.** If `exit` does not return in time, or the module still holds registrations the kernel cannot revoke (fixtures `kmbad_hang`, `kmbad_leak`), it becomes `Zombie` in `/proc/modules` (`ZOMBIE:` on the console). Its slot and image are never freed, reload of that name is refused, and its gates stay closed. Only a reboot clears it.
- **Unloadable today:** hello, virtio_rng, virtio_net, nvme, usb_hid, usb_storage, uvc, e1000e (the e1000e exit also returns its 258 DMA pages), virtio_keyboard, virtio_snd, hda, ena, r8169, mt7921, i2c_i801, usbfs, the file systems (xfs, fat, fuse, overlay) and the sensor and power modules (an open `/dev/pipewire` pins the sound modules with EAGAIN; the input and sound backends are released on unload), plus the `kmbad_*` fixtures.
- **Disks.** `kapi_blk_remove` waits up to 5 s for the requests inside the module's block functions. 0 means that none is left and none will come, so the module may free the disk (`usb-storage` does on every unplug); 1 means that one is still there and the memory has to stay.
- **nvme.** The module has an `exit` (the image had none, so it was never unloadable and every `rmmod` answered `EBUSY`). `unload_quiesce` shuts every controller down (queues deleted, `CC.SHN`), `exit` then clears `CC.EN` and forgets the controllers so a reload probes from scratch; the disks themselves were already taken back by the block registry. An open namespace fd refuses the unload. Module `init` now fails (`-5`, state reset) when the controllers answered but no namespace reached the block registry, instead of loading without a disk, and `kapi_blk_register` failures are logged with their reason. A flush after `CC.SHN` is committed, not failed (the shutdown already flushed the cache).
- **Failed init.** The upper gate is closed and drained before a failed init's registrations are taken back and its pages freed, so nothing can call into a half-initialised module. `modules.blacklist` stops boot-time and alias loads only; an explicit `kmodctl load` always goes through. A module whose failed init left something that cannot be taken back (a permanent table, a registration without an unregister) stays listed as `Failed`: its pages cannot be freed, so loading it again answers `EBUSY` until reboot. Otherwise it is dropped and the load can be retried.
- **Refusals say why.** Every `EBUSY` or `EAGAIN` before the busy scan logs its reason (`not unloadable`, `begin_unload refused`), and the busy scan itself logs the block-handle paths it checked.
- **Known gaps.** Pages a module still owns at exit are logged (`exit left N DMA pages owned`) and never freed (no IOMMU).
- **Tests.** `scripts/kmod/unloadtest.sh <arch>` (`UPPER=1` for the upper-edge cases), `scripts/kmod/e1000etest.sh` (x86_64, x10 reload with traffic and a zero-leak check), and `scripts/kmod/kmodregress.sh <arch>`, which runs them with a `KMOD_TEST` build. Like `autoloadtest.sh` they are standalone host scripts, not part of the default all-Y regress.

**Fixed register addresses.** A module whose registers are at a constant address (the Raspberry Pi blocks) calls `kmod_kapi::plat::board_is(board_soc::...)` in its init before it maps or touches anything, and returns -19 when the kernel is for another board. The answer (`kapi_board_soc`) is the board the kernel was built for, not the device tree: a kexec FDT is a synthetic `linux,dummy-virt` on the Pi 5 too, and QEMU `raspi4b` boots without a DTB.

## 8. Testing

All of this is in the regression/ktest tooling and runs in QEMU:

- **`ktest=kmodkapi`** ([kernel/src/ktest.rs](../../kernel/src/ktest.rs)) exercises the exports and per-callback-kind failed-init release, on both arches.
- **`scripts/kmod/selftest.sh <arch>`** is the module pipeline self-test; **`scripts/kmod/autoloadtest.sh <mod>`** builds a kernel with that driver `=m` and asserts the device works through alias autoload, and that blacklisting it removes the device. Cases: e1000e, virtio_rng, virtio_net (via `nettest`), virtio_keyboard, virtio_snd, hda, iwlwifi, usb_hid, bt, virtio_blk/nvme (negative cases), and `of`.
- **`scripts/kmod/rootmodtest.sh <nvme|usb_storage|sdhci>`** (bus chosen by `LEANDROS_ROOTFS_BUS`) builds a kernel with that storage driver `=m`, boots with the root on that bus and asserts the root mounts through the initrd module path. aarch64 results: nvme PASS, usb_storage PASS, sdhci PASS (`-M raspi4b`). `sdhci` is aarch64 only. The sdhci module reports a fixed 256 GiB capacity because it does not decode C_SIZE, so other card sizes are not reported correctly.
- **`kmodsuitetest.py`** (in the default regress list) makes a private `=m` variant of the tree and, in a QEMU guest with an extra NVMe disk, runs real `kmodctl` load/unload cycles: virtio_net three times (eth0 gone after `rmmod`, back after load, DHCP and a gateway ping each time), nvme (read a known block, `rmmod` refused while an fd is open, accepted after close, three cycles), and load-only smoke for iwlwifi, brcmf, ena and r8169. On aarch64 it also loads the Raspberry Pi modules (sdhci as its Pi 4 variant, v3d, rpi_hevc, bcm2711_thermal, macb, hdmi_audio) with 4 GiB of RAM, where the Pi 4 SD registers are ordinary RAM (checked for the driver's writes), and in a second boot with 1 GiB, where sdhci would fault on them. Each must answer ENODEV; sdhci, v3d, rpi_hevc and bcm2711_thermal must also log the refusal of `board_is` (`wrong board: ... no register touched`), because an access to the Pi 5 addresses need not fault on `virt`: under HVF or KVM a read with no device behind it can return 0. The console log must show no panic, oops, data abort or Zombie. virtio_net, nvme, iwlwifi, brcmf and sdhci build as modules again since lane kmodport added the kapi exports they needed (irq free, MSI-X disable with owner checks, `kdiag`, DMA cache, `ksync`, park/poll points) and a Pi 5 SD-only pin ABI (`kapi_pi5_pins`: SD power and 1.8 V requests follow the built-in driver's policy; the kernel whitelist covers the SD lines only). A boot with `kmod.helper=1` checks the modprobe helper: blacklist, alias, options and install lines, who may cause a request, what the helper inherits, the limits, and the fallback.
- **`kexecblktest`** (`runtests ... kexecblk`) is the root-on-module gate: a kernel built `MODULES=y VIRTIO_BLK=m` is kexec'd and must mount root.
- **`usbunplugtest.py`** covers USB hot-unplug and not-ready devices, including the `hid` case.
- **`bidcheck.py`** (`scripts/kmod/bidcheck.py build <arch>`, last step of the build) fails the build if a shipped kernel variant has no `lib/modules/<its build-id>/` in the initrd, so a stale or mismatched initrd cannot ship.

## Adding a new module

1. Make the Kconfig symbol `tristate` in [drivers/Kconfig](../../drivers/Kconfig) (default `y`) and add a stub in `drivers/src/stubs/` with the entry points other code calls.
2. Put the driver behind a `kenv` seam so no `use crate::...` reaches past it.
3. Add `modules/<dash-name>/` (a `staticlib`, `kmod_rt::module!`, the driver via `#[path]`, `kenv` re-exporting `kmod_kapi`) and a [modules/SLOTS](../../modules/SLOTS) line (underscore name, first slot, count; keep slots clear of 1022-1023).
4. Add any missing `kapi_*` exports in `kernel/src/kmod/exports/` (add the `sym!` line to the `ksymtab!` list; `NEXPORTS` follows by itself), with a `RegKind` if a new registration needs per-owner release.
5. Declare the device ids in the `module!` macro so `modules.alias` is generated; if the module must exist before root, add its name to [modules/BOOT](../../modules/BOOT).
6. Build with the symbol `=m` for both architectures; read the `kmodpost:` guard messages if the build fails.
7. Add an `autoloadtest.sh` case and, if relevant, extend `kmodkapi`; run `bidcheck.py`.
8. Confirm the default (`=y`) kernel still builds and passes regress unchanged.

## See also

- [boot.md](boot.md) — Limine and the initrd hand-off
- [hardware/pc.md](../hardware/pc.md), [hardware/](../hardware/) — drivers that are candidates for modules
- [getting-started/building.md](../getting-started/building.md#kernel-configuration-kconfig) — `menuconfig.sh` and defconfigs

## fuse as fuse.ko

`FUSE_FS` is a `tristate` (default `y`). `CONFIG_MODULES=y` + `CONFIG_FUSE_FS=m` builds `modules/fuse` (slots 456-459) from the same `servers/fuse` crate (`module` feature, `kenv.rs` over the generic `kapi_*` file-system group). The module owns `/dev/fuse` (char 10:229, `kapi_chrdev_register`) and the `fuse` type; `mount -t fuse[.sub]` autoloads it (`fs fuse`), and so does opening an existing 10:229 node (`char 10 229`). `rmmod fuse` is EAGAIN while a mount exists or `/dev/fuse` is open. Design: [fs-module-abi.md](../design/fs-module-abi.md) "FUSE as a module". Test: `runtests --suite fusemod`; farm kernel variant: `fleet run --kcfg fusemod` (`configs/fusemod.config`).

## usbfs as usbfs.kmod (CONFIG_USB_DEVIO)

`/dev/bus/usb/BBB/DDD` (char 189, `((bus-1)*128 + devnum-1)`, root 0600) with the USBDEVFS ioctls libusb needs, for devices no specific driver wants . Tristate, `default n`: `=m` builds `modules/usbfs` (alias `usb * * * * *`, so the enumerator loads it for a device nobody wants, or `kmodctl load usbfs`), `=y` compiles the same `modules/usbfs/src/devio.rs` into the kernel (`kernel/src/usbfs_builtin.rs`, owner 0 = no gate).

- **Registry**: a class driver whose ids are all wildcards is a *fallback* (`class::Driver::fallback`): tried after every specific driver, never offered audio or Bluetooth functions, and it does not stop `wants_or_load` from autoloading a specific module. The usb alias hook now tries every matching alias in order (a blacklisted or failing module hands the interface on).
- **kapi**: `kapi_usb_dev_info`, `kapi_usb_ep_config` (rings for the bulk/interrupt endpoints of one interface alternate setting, optional SET_INTERFACE), `kapi_usb_xfer` (one synchronous bulk/interrupt transfer, one in flight per endpoint), `kapi_usb_ep_clear_halt`, `kapi_usb_reset` (port reset in place, all endpoints but 0 are gone after it); `kapi_chrdev_*` grew an `ioctl` op, keyed polls (`CHR_KEYED_POLL`, `kapi_chrdev_wake`), nested names (`bus/usb/001/002`) and `kapi_chrdev_hide` (unplugged device: node gone, open fds live on until closed).
- **Supported**: GET_CAPABILITIES, CLAIM/RELEASEINTERFACE, SETINTERFACE, SETCONFIGURATION (the current one), GETDRIVER (ENODATA), IOCTL disconnect/connect (ENODATA), DISCONNECT_CLAIM, CONNECTINFO, GET_SPEED, CLEAR_HALT/RESETEP, CONTROL, BULK, SUBMITURB (control, bulk, interrupt; one kernel thread per URB), REAPURB/REAPURBNDELAY, DISCARDURB, poll (POLLOUT on a completed URB, POLLHUP|POLLERR on unplug), read() = device + active configuration descriptor. Not supported: isochronous URBs, other configurations, streams, mmap.
- **USBDEVFS_RESET** (`drivers/usb/src/devreset.rs`, `xhci/reset.rs`): port reset, xHCI Reset Device, Address Device, device and configuration descriptor compared, SET_CONFIGURATION, then the endpoints and alternate settings of the claimed interfaces. Claims, node and device number stay. Pending URBs end with ENOENT (control: ESHUTDOWN). The hot-plug scan leaves the root port alone meanwhile. Also for devices behind a hub. EBUSY, with nothing done to the device, for a hub, a device that another driver uses, and a port that stays busy for 10 s. A device that left, changed or does not answer gives ENODEV and is enumerated again. Two resets of one device run one after the other.
- **Limits**: waits in the controller code spin, so a pending IN URB polls one packet in 1 ms slices with a sleep growing to 40 ms between (idle cost about 0.03 core); partial data is kept across slices and a TD that completes while its endpoint is stopped is returned, not dropped. The kill of a process ends its BULK, its wait for an endpoint and a transfer that is on the controller; the transfer is cancelled there as after a timeout, before its buffer is freed. URBs run on one FIFO worker per endpoint (completion in submission order, control URBs and control ioctls serialised on EP0), 16 MiB of URB memory per open description (ENOMEM beyond), at most 32 workers; unload waits for every worker. A specific module loaded after usbfs claimed a device does not take it over until replug.
- **Test**: `.claude/skills/run-leandros/usbfstest.py` (private `--kconfig usbfsmod` build, or `usbfsy` for the built-in one; guest program `userland/usbfstest`).
