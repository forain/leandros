# Hardware

LeandrOS is developed almost entirely under QEMU, on two architectures, but it also boots on real
machines: a Raspberry Pi 5 runs the COSMIC desktop from its SD card, an x86_64 UEFI PC boots from a USB
stick and brings up NVIDIA's GSP firmware on an RTX 3070, and an Intel laptop runs from a stick or next to Linux on its NVMe. This section describes
which targets exist, how far each one gets, and the drivers behind them.

## Supported targets

| Target | Boot protocol | Status |
|---|---|---|
| x86-64 (QEMU q35) | Limine UEFI | Working |
| AArch64 (QEMU virt) | Limine UEFI (default), or DTB via `-kernel` (`--direct`) | Working |
| AArch64 (QEMU raspi4b) | BCM2711 board model, `--raspi4b` | SDHCI and mailbox test path only |
| Raspberry Pi 5 | RPi firmware flat-image load + BCM2712 DTB (`--rpi5`), or RPi UEFI + Limine | Serial console, F2FS root on the SD card (written only if it is LeandrOS's own; UHS-I SDR104 with ADMA2), Ethernet, Wi-Fi (WPA2, WPA3), USB, HDMI display through the HVS (opt-in KMS driver with modes, hotplug, planes and a second HDMI output) and COSMIC rendering on V3D, hardware HEVC decode, tryboot A/B card kernels, dual boot with Raspberry Pi OS or Batocera, USB-root profile, KVM at EL2 |
| x86-64 real PC (UEFI) | Limine UEFI from a USB stick | Root on the stick, USB keyboard/mouse, Realtek Ethernet, Intel HD Audio; NVIDIA RTX 3070 boots GSP-RM and renders through NVK/Zink, so COSMIC and Firefox run |
| AWS EC2 (Nitro, x86_64 and Graviton) | Limine UEFI from an EBS AMI | Image and AMI tooling, EBS NVMe quirks, the ENA driver (mock-tested, LLQ, MSI-X) and IMDS first-boot setup; unproven on a real instance ([aws-ec2.md](aws-ec2.md)) |
| x86-64 laptop (HP EliteBook 840 G5, all Intel) | Limine UEFI from a USB stick, or the NVMe next to Linux (systemd-boot entry) | Root on the stick or the NVMe, i915 with iris/ANV so COSMIC runs (X/Y-tiled scanout), Wi-Fi with WPA3, Bluetooth, e1000e, ACPI battery/AC/backlight, I2C touchpad, webcam, microphone; external HDMI works (opt-in), DP unverified; S3 unresolved ([laptop.md](laptop.md)) |

Every change must be tested on **both** architectures — cross-platform parity is a project invariant,
not a nice-to-have. QEMU parity is necessary but not sufficient for real hardware: whole classes of
bugs (cache attributes, load addresses, peripheral clocks, firmware-left-running controllers) are
invisible in an emulator by construction. See
[development/methodology.md](../development/methodology.md) and the bring-up records in
[raspberry-pi-5.md](raspberry-pi-5.md) and [pc.md](pc.md).

## Host platforms

Both macOS and Linux hosts build and boot the full system. `run-qemu.sh` picks the fastest
accelerator the host can actually provide for the requested guest:

| Host | Guest | Accelerator |
|---|---|---|
| macOS (Apple Silicon) | aarch64, UEFI boot | HVF |
| Linux, `/dev/kvm` writable | matching arch | KVM |
| anything else (incl. cross-arch) | any | TCG software emulation |

A hypervisor virtualises, it does not translate — so a mismatched host/guest arch always falls back
to TCG, which is *much* slower (a COSMIC session on TCG needs several minutes to settle). Override
with `--hvf`, `--kvm`, or `--tcg`. The accelerator is therefore a property of the *host/guest pair*,
not of the guest architecture: on a Mac aarch64 is fast and x86_64 is emulated, on an x86_64 Linux
box it is the other way round. A bug that shows up "only on x86_64" may really be "only on TCG".
Details of every flag are in [getting-started/running.md](../getting-started/running.md); the
virtual hardware itself is described in [virtual-machines.md](virtual-machines.md).

## Pages in this section

- [raspberry-pi-5.md](raspberry-pi-5.md) — the `rpi5` build, SD-card preparation and deployment, the
  serial console, the six bring-up bugs QEMU could not show, SDHCI (ADMA2, UHS-I, the interrupt wait) and its write lock, card kernel slots
  (tryboot) and dual boot, the VideoCore mailbox framebuffer, V3D scanout through the HVS, the `pi.kms` display driver, the HEVC decoder, PCIe/RP1, Wi-Fi (WPA3),
  HDMI audio, the V3D GPU, KVM on the real board and `scripts/device-update.sh`.
- [pc.md](pc.md) — booting a real x86_64 PC: the USB-stick root (xHCI, bulk-only transport, SCSI,
  `/dev/root`), USB keyboards and mice, the on-stick kernel log, CPU enumeration on sparse APIC
  IDs, the NVIDIA RTX 3070 (GSP-RM, NVK, KMS, Zink), the r8169 NIC, the test stick, the storage
  performance work that the slow stick forced, NVIDIA as a loadable module, and the HP EliteBook 840 G5 (ACPI power, warm reboot,
  suspend, I2C touchpad, USB-C guards, webcam) and its trial-kernel update script.
- [laptop.md](laptop.md) — the EliteBook's display stack (panel EDID, linear/X/Y-tiled and CCS scanout, display workarounds, external HDMI and DP and the multi-monitor
  sequencers), the 8265 Wi-Fi (HT40 and A-MSDU opt-ins, WPA3), and booting and updating next to Linux (`--via-linux`).
- [virtual-machines.md](virtual-machines.md) — the QEMU machine models, accelerators (a Pi as a KVM host, LeandrOS as a hypervisor), HVF and the GICv3 port, the
  virtio device set, direct boot, the UTM VM on macOS, and the GPU-capable QEMU build for the Mac.
- [aws-ec2.md](aws-ec2.md) — the EC2 image and AMI tooling, the ENA driver, Nitro timing and what is still unproven on a real instance.
- [drivers.md](drivers.md) — the `drivers` crate and its satellites (`usb`, `nvidia-rm`, `wifi`; also the r8169, Intel HD Audio, Pi 5 and i915 drivers):
  PCI, the virtio transports, interrupts, the block layer, firmware loading, and the rules every
  driver follows.

## See also

- [kernel/boot.md](../kernel/boot.md) — Limine (revision ≥ 6), DTB and direct boot, the hand-off to init
- [kernel/arch-aarch64.md](../kernel/arch-aarch64.md), [kernel/arch-x86_64.md](../kernel/arch-x86_64.md)
- [graphics/README.md](../graphics/README.md) — the GPU-only rendering policy that decides whether a
  machine gets a desktop
