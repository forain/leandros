# Hardware

LeandrOS is developed under QEMU on two architectures and runs on real machines: a Raspberry Pi 5,
x86_64 UEFI PCs (a desktop with an NVIDIA GPU, an all-Intel laptop) and AWS EC2 instances. This section
says which targets exist, how to put the system on each, what works there, and which driver and option
belong to which device.

## Supported targets

| Target | How it boots | What works |
|---|---|---|
| QEMU x86_64 (`q35`) | Limine UEFI | Everything; the reference machine |
| QEMU aarch64 (`virt`) | Limine UEFI, or `-kernel` with a device tree (`--direct`) | Everything; the reference machine |
| QEMU aarch64 (`raspi4b`) | `-kernel` on the BCM2711 model (`--raspi4b`) | A test path for the SD card and mailbox drivers only |
| [Raspberry Pi 5](raspberry-pi-5.md) | The Pi firmware loads a flat kernel image (`--rpi5`), or Pi UEFI and Limine | Root on the SD card, Ethernet, Wi-Fi (WPA2, WPA3), USB, Bluetooth, COSMIC on the V3D GPU over HDMI, hardware HEVC decode, HDMI audio, tryboot kernel slots, dual boot, KVM |
| [x86_64 desktop PC](pc.md) | Limine UEFI from a USB stick | Root on the stick, USB keyboard and mouse, Realtek Ethernet, Intel HD Audio, COSMIC and Firefox on an NVIDIA RTX 3070 (OpenRM, NVK, Zink) |
| [x86_64 laptop](laptop.md) (HP EliteBook 840 G5) | Limine from a USB stick, or the internal NVMe next to Linux | COSMIC on the Intel GPU, Wi-Fi (WPA3), Bluetooth, Ethernet, battery, backlight, touchpad, webcam, microphone, external HDMI (opt-in). DisplayPort is unverified and suspend to RAM does not resume |
| [AWS EC2](aws-ec2.md) (Nitro, x86_64 and Graviton) | Limine UEFI from an EBS image | NVMe root, ENA network, first-boot SSH key from the instance metadata; run on t3a, t4g, c6id and c7gd instances |

Every change must work on **both** architectures. A green QEMU run is evidence about logic, not about
hardware: load addresses, caches, peripheral clocks, DMA coherency and controllers the firmware left
running are invisible in an emulator. See [development/methodology.md](../development/methodology.md).

Ready-made images for the PC and the Raspberry Pi 5 are described in [releases](../development/releases.md).

## Host platforms

macOS and Linux hosts both build and boot the full system. `run-qemu.sh` picks the fastest accelerator
the host has for the guest:

| Host | Guest | Accelerator |
|---|---|---|
| macOS on Apple Silicon | aarch64 (UEFI boot) | HVF |
| Linux with a writable `/dev/kvm` | the host's architecture | KVM |
| Anything else, and every cross-architecture pair | any | TCG (software emulation, much slower) |

`--hvf`, `--kvm` and `--tcg` override the choice. The accelerator belongs to the host and guest pair,
not to the architecture: a fault seen "only on x86_64" on a Mac may be a fault seen only under TCG. All
launcher flags are in [getting-started/running.md](../getting-started/running.md).

## Pages in this section

- [virtual-machines.md](virtual-machines.md): the QEMU machines, accelerators, the virtio device set,
  the UTM bundle and the GPU-capable QEMU for macOS.
- [raspberry-pi-5.md](raspberry-pi-5.md): building for the Pi, preparing and updating a card, and every
  Pi driver with its options.
- [pc.md](pc.md): booting a PC from a USB stick, the USB stack, the kernel log on the stick, power and
  suspend, the NVIDIA GPU, Realtek Ethernet, and the AMD desktop.
- [laptop.md](laptop.md): the EliteBook: boot next to Linux, display and external outputs, battery and
  backlight, touchpad, webcam, Wi-Fi.
- [aws-ec2.md](aws-ec2.md): the EC2 image and AMI scripts, the ENA and NVMe drivers on Nitro, and the
  performance baseline.
- [drivers.md](drivers.md): the driver crates, PCI, interrupts, block devices, firmware loading,
  Wi-Fi, sensors, the watchdog, and the rules every driver follows.

## See also

- [kernel/boot.md](../kernel/boot.md): Limine, device tree and direct boot, and the kernel command line
- [kernel/arch-aarch64.md](../kernel/arch-aarch64.md), [kernel/arch-x86_64.md](../kernel/arch-x86_64.md)
- [kernel/modules.md](../kernel/modules.md): which drivers build as loadable modules
- [graphics/README.md](../graphics/README.md): why a machine without a GPU renderer gets no desktop
