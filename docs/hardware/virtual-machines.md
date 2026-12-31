# Virtual machines

Almost all LeandrOS development and testing happens in QEMU, on an x86_64 `q35` machine and an aarch64
`virt` machine with a fixed set of virtio devices. This page describes those machines, the accelerators,
the device set and why each device is configured as it is, the UTM bundle for macOS, and the QEMU build
with GPU support for Macs. How to launch them (flags, environment variables, networking, display) is in
[getting-started/running.md](../getting-started/running.md).

## Machine models

| Guest | Machine line (from `scripts/run-qemu.sh`) | CPU | Firmware |
|---|---|---|---|
| x86_64 | `-machine q35 -smp 4,sockets=1,cores=2,threads=2` (`q35,i8042=off` with `--no-i8042`) | `-cpu host` under KVM, `-cpu max` under TCG | OVMF, then Limine |
| aarch64 | `-machine virt,gic-version=3 -m ${LEANDROS_QEMU_MEM:-4G} -smp 4` (under KVM: `gic-version=host`) | `-cpu host` under HVF or KVM, `-cpu max,lpa2=off` under TCG | AAVMF, then Limine |
| aarch64 `--direct` | The same `virt` machine, `-kernel` with QEMU's device tree | `-cpu max`, TCG | None |
| aarch64 `--raspi4b` | `-machine raspi4b -m 2G -smp 4` (BCM2711, GIC-400) | Fixed Cortex-A72, TCG | None |

- Guest RAM is 4 GiB by default (`LEANDROS_QEMU_MEM`); `raspi4b` is fixed at 2 GiB.
- The x86_64 guest has two threads per core, so the scheduler sees a real SMT topology.
- `lpa2=off` is needed: with 52-bit physical addresses advertised, Limine hangs in its hand-off and the
  kernel never prints.
- Both UEFI paths boot through Limine (protocol revision 6 or newer). `--direct` and `--raspi4b` skip
  the boot loader; the initrd is then placed with `-device loader` at an address the kernel knows
  (`0x48000000` on aarch64).
- `--direct` is the only QEMU path that runs the aarch64 entry stub's own MMU, cache and page-table
  setup, which is the code real ARM boards run (see [raspberry-pi-5.md](raspberry-pi-5.md)).

Boot details are in [kernel/boot.md](../kernel/boot.md).

## Accelerators

| Host | aarch64 guest | x86_64 guest |
|---|---|---|
| Apple Silicon Mac | **HVF** (UEFI path only) | TCG |
| x86_64 Linux with a writable `/dev/kvm` | TCG | **KVM** |
| aarch64 Linux with a writable `/dev/kvm` | **KVM** | TCG |

A hypervisor does not translate, so the fast architecture depends on the host. Report the accelerator
together with the architecture: a fault that shows only under TCG is not an architecture fault. TCG is
also far slower (a COSMIC session takes minutes to settle) and its timing shows and hides different
races than KVM or HVF.

### aarch64 KVM on a Pi 5

A Raspberry Pi 5 that runs Linux is an aarch64 KVM host for LeandrOS guests. Its GIC is a GICv2, which
KVM cannot present as GICv3, so under KVM the machine line uses `gic-version=host`; the kernel detects
GICv2 or GICv3 at boot, so the same image runs. The QEMU packaged there has no virglrenderer: tests that
need a virgl GPU fail or skip on that host.

### LeandrOS as the hypervisor

The kernel can also be the KVM host (`CONFIG_KVM`: on by default on x86_64, off on aarch64; see
[kernel/kvm.md](../kernel/kvm.md)). The aarch64 variant is built with
`./scripts/build-all.sh --arch aarch64 --kconfig kvm` and never used for releases. To test it in QEMU
the harness starts `virt` with `virtualization=on` (`LEANDROS_VIRT=1`) and, for the GICv2 variant,
`LEANDROS_GIC=2`. The meta-suite `kvmgate` runs the suites `kvm`, `kvmv2`, `kvmmte` and `kvmvhe`. The
same kernel on the real board is in [raspberry-pi-5.md](raspberry-pi-5.md#kvm-on-the-pi).

### HVF and the GICv3 port

QEMU 11.1 and newer refuse an HVF guest on a GICv2 machine, so the kernel drives GICv2 and GICv3 and
every launcher passes `gic-version=3`. The kernel tells them apart by writing `GICD_CTLR.ARE` and
reading it back (it sticks only on v3) and logs the evidence in a `[GIC]` line. Two other tests do not
work and should not be tried again: `ID_AA64PFR0_EL1.GIC` reads 0 under HVF, and reading `GICD_PIDR2` at
its v3 offset faults on a v2 machine.

The GICv2 path is used by Pi builds and can be forced under TCG with
`LEANDROS_QEMU_EXTRA="-machine virt,gic-version=2"`. Details:
[kernel/arch-aarch64.md](../kernel/arch-aarch64.md).

HVF has two more hazards:

- **Device register access.** HVF can emulate only a plain load or store. An access with base-register
  writeback makes QEMU abort with `Assertion isv failed`, so drivers use single `ldr`/`str`
  instructions (see [drivers.md](drivers.md#rules-every-driver-follows)).
- **A silent boot.** QEMU's errors go to its stderr log, which the runner keeps: read it first. Then
  check that the image was not built with `--rpi5` or `--raspi4b`, which print nothing on `virt`.

## The virtio device set

| Device | QEMU option | Kernel driver | Notes |
|---|---|---|---|
| Boot disk | `virtio-blk-pci,...,bootindex=0` | `drivers/src/virtio_blk.rs` | The Limine FAT image: `vda`, its ESP `vda1` |
| Root disk | `virtio-blk-pci` on `f2fs-data0-<arch>.img` | same | `vdb`, mounted as `/dev/root` |
| Home disk | `virtio-blk-pci` on `f2fs-data1-<arch>.img` | same | `vdc`, mounted at `/home` by label |
| GPU | `virtio-gpu-pci`, `virtio-gpu-gl-pci`, `virtio-vga-gl` (x86_64); `venus=on,blob=on` for Venus | `drivers/src/virtio_gpu.rs` | [graphics/virtio-gpu.md](../graphics/virtio-gpu.md) |
| Sound | `virtio-sound-pci,streams=1` and an `-audiodev` (none for a VM without a display) | `drivers/src/snd.rs` | [audio.md](../audio.md) |
| Network | `virtio-net-pci` with user-mode networking or `socket_vmnet` | `drivers/src/virtio_net.rs` | [servers/networking.md](../servers/networking.md) |
| Entropy | `virtio-rng-pci` (added last, so no other device changes slot) | `drivers/src/virtio_rng.rs` | Seeds the kernel random generator |
| Keyboard, pointer | `virtio-keyboard-pci`, `virtio-tablet-pci` | `drivers/src/virtio_keyboard.rs` | `event0`, `event1`; [input.md](../input.md) |
| Optional USB | `qemu-xhci` with `usb-storage`, `usb-kbd`, `usb-mouse`, `usb-tablet` | `drivers/usb` | `--usb-stick`, `--usb-input`; [pc.md](pc.md) |

`build-all.sh` creates the root image on every build and the home image only when it is missing.
`--reset-home` (on `build-all.sh`, `run-qemu.sh` or `make-utm-vm.sh`) starts `/home` over. A VM that was
killed instead of powered off leaves a root that the next mount reports as not cleanly unmounted.

### Why `disable-legacy=on`

Transitional virtio-blk devices deadlock QEMU 10.x on the `virt` machine: their notification is handled
inside the register write, where QEMU's block layer cannot run. Modern-only devices use another path,
so the aarch64 command line passes `disable-legacy=on` for disks, network, sound and entropy. The
x86_64 command line keeps transitional disks and network, which `q35` handles; the drivers accept both
device IDs.

### Interrupts

The network, input, sound and entropy drivers poll their queues and set the PCI **Interrupt Disable**
bit: a device whose interrupt status is never read holds its line asserted, and on `virt` the four
shared PCI lines would then flood the GPU's interrupt. The GPU and virtio-blk take interrupts (MSI-X on
x86_64, a shared line on aarch64); virtio-blk polls for 50 µs and then sleeps until the interrupt. With
the GICv3 ITS, aarch64 virtio-net and NVMe can use MSI-X too (not under HVF, which has no ITS). See
[drivers.md](drivers.md#interrupts).

### Entropy

`virtio-rng` matters most under HVF, where the CPU offers no random-number instruction and the boot seed
would otherwise be timing jitter alone. The driver adds to the CPU sources (`RDSEED`, `RDRAND`, `RNDR`),
jitter and a device tree seed; it never replaces them. The boot log names every source
(`virtio-rng=64B cpu=none jitter=...`). Without the device the kernel logs `[RNG] no virtio-rng device`
and goes on. The firmware's `EFI_RNG_PROTOCOL` cannot be used, because Limine has left the boot services
before the kernel runs.

### Power and reset

A guest `poweroff` ends QEMU through ACPI S5 (x86_64) or PSCI `SYSTEM_OFF` (aarch64). A guest reboot
restarts the VM through the firmware, as on a real machine; `LEANDROS_NO_REBOOT=1` makes QEMU exit on
any reset instead. `raspi4b` has no PSCI and halts.

## UTM on macOS

`scripts/make-utm-vm.sh` builds a UTM bundle (`LeandrOS-aarch64.utm`) that boots the aarch64 system
under UTM's QEMU with HVF, up to a COSMIC session. Run it again after every `build-all.sh`; the images
are copy-on-write clones, so this takes seconds. The VM keeps its own `/home`.

```sh
scripts/make-utm-vm.sh [--name NAME] [--dest DIR] [--gl] [--mem MiB] [--cpus N] \
                       [--serial-tcp PORT] [--debug-log] [--reset-home]
```

What differs from `run-qemu.sh`, and why:

- **Drives.** UTM's sandbox opens only images in its drive list, and its own virtio interface lacks
  `disable-legacy=on`. The script declares the drives without an interface and adds its own
  `virtio-blk-pci` devices.
- **Sound** uses its own CoreAudio backend, because UTM's sound device is not modern-only.
- **USB is off**, so UTM adds no USB input devices; the virtio keyboard and tablet are used.
- **Display.** UTM's firmware has no virtio-gpu display driver, so Limine passes no framebuffer and the
  kernel brings up the console on virtio-gpu itself. `--gl` selects `virtio-gpu-gl-pci` (UTM bundles
  virglrenderer).
- **Serial.** The console is UTM's terminal window; `--serial-tcp PORT` makes it a TCP server for
  scripts.

If the VM seems to stop silently at start, look at UTM's crash reports. UTM caches the configuration
while it runs, so quit it fully before the bundle is rebuilt.

## GPU-capable QEMU on macOS

Homebrew's QEMU has no virglrenderer, so on a Mac the guest would have no hardware renderer and
therefore no desktop. `scripts/mac-qemu-gpu/build.sh` builds a QEMU from pinned sources with ANGLE
(Metal, or Vulkan through MoltenVK with `--angle-vulkan`), libepoxy, virglrenderer and a small patch for
`egl-headless`. `run-qemu.sh` finds the installed prefix by itself (`LEANDROS_QEMU_PREFIX` overrides it)
and then resolves `--gpu auto` to virgl, shown over VNC. Venus does not work on the Mac. See
[graphics/zink-and-virgl.md](../graphics/zink-and-virgl.md).

## What a virtual machine cannot tell you

QEMU tests logic, not hardware. Under TCG there are no caches and exclusive loads always work; QEMU
loads ELF files by entry point, has its own memory map and clocks, stops USB controllers when the
firmware exits, and gives dense APIC IDs. Each of these hid a fault that only a real machine showed
(see [raspberry-pi-5.md](raspberry-pi-5.md#bring-up-six-bugs-qemu-could-not-show) and [pc.md](pc.md)).

## Code and tests

- Launchers: `scripts/run-qemu.sh`, `scripts/make-utm-vm.sh`, `scripts/mac-qemu-gpu/build.sh`
- Kernel: `arch/aarch64/src/gic.rs` (GIC detection), `drivers/src/virtio_*.rs`, `sched/src/random.rs`,
  `kernel/src/power.rs`
- The regression suites run on both architectures under each accelerator the farm has; see
  [development/testing.md](../development/testing.md).
- `LEANDROS_X86_KVM_LEVEL=0xd` limits the guest's CPUID range to imitate an EC2 Nitro guest (suite
  `nitrolevel`, [aws-ec2.md](aws-ec2.md#testing-without-aws)).

## See also

- [getting-started/running.md](../getting-started/running.md): flags, networking, display and audio
- [drivers.md](drivers.md): the drivers behind these devices
- [development/debugging.md](../development/debugging.md): serial capture and the QEMU monitor
