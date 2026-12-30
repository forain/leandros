# Drivers

The `drivers` crate and its satellites (`usb`, `nvidia-rm`, `wifi`) hold the device drivers of
LeandrOS. This page is the map of them: which file drives which device and where it is described, how
PCI, interrupts, block devices and firmware loading work, the Wi-Fi drivers, sensors and the watchdog,
and the rules every driver follows.

## Where drivers run

Drivers run in kernel mode, built into the kernel image or loaded as modules. Userspace never calls a
driver directly: each device class is behind a server (VFS, f2fs, DRM, evdev, PipeWire, tty, net) that
takes the system call and calls the driver. A driver fault is a kernel fault. See
[servers/README.md](../servers/README.md) and [kernel/README.md](../kernel/README.md).

Many drivers build as loadable modules with a Kconfig choice of `y`, `m` or `n`: the network cards
(e1000e, r8169, ENA, macb, virtio-net), Wi-Fi (iwlwifi, brcmf, mt7921), sound (HDA, virtio-snd, Pi HDMI
audio), graphics (i915, V3D, NVIDIA), storage (NVMe, virtio-blk, USB storage, sdhci), input (USB HID,
virtio-keyboard), the webcam, Bluetooth, the Pi's HEVC decoder, and the sensors. How modules are built,
found and loaded is in [kernel/modules.md](../kernel/modules.md).

## Module map

Paths are under `drivers/src/` unless they say otherwise.

| Device | Files | Described in |
|---|---|---|
| PCI bus | `pci.rs` | [below](#pci) |
| Interrupts, MSI, MSI-X | `irq.rs` | [below](#interrupts) |
| virtio disk | `virtio_blk.rs` | [below](#block-devices) |
| virtio network | `virtio_net.rs` | [servers/networking.md](../servers/networking.md) |
| virtio keyboard and tablet | `virtio_keyboard.rs` | [input.md](../input.md) |
| virtio entropy | `virtio_rng.rs` | [virtual-machines.md](virtual-machines.md#entropy) |
| virtio sound | `snd.rs` | [audio.md](../audio.md) |
| virtio GPU | `virtio_gpu.rs` | [graphics/virtio-gpu.md](../graphics/virtio-gpu.md) |
| DRM and KMS core | `drm_device_interface.rs`, `drm_driver.rs`, `kms.rs`, `drm/`, `gpu_uapi.rs`, `gpu_kms.rs` | [graphics/drm-kms.md](../graphics/drm-kms.md) |
| Framebuffer console | `framebuffer.rs`, `vector_font.rs` | [graphics/console.md](../graphics/console.md) |
| Block registry, partitions, `/dev/root` | `blockdev.rs`, `blkdev.rs`, `partscan.rs`, `iostats.rs` | [below](#block-devices), [pc.md](pc.md#choosing-the-root-devroot) |
| NVMe | `nvme.rs` | [below](#nvme) |
| USB (xHCI, storage, keyboards and mice, webcam) | `drivers/usb/`, `usb_hcd.rs`, `usb_storage.rs`, `usb_hid.rs` | [pc.md](pc.md#the-usb-stack), [laptop.md](laptop.md#webcam) |
| Intel HD Audio | `hda.rs`, `hda_capture.rs` | [audio.md](../audio.md) |
| Realtek Ethernet | `r8169.rs`, `r8169_hw.rs` | [pc.md](pc.md#ethernet-realtek-r8169) |
| Intel Ethernet (I219, 82574L) | `e1000e.rs`, `e1000e_hw.rs` | [servers/networking.md](../servers/networking.md) |
| Amazon ENA | `ena.rs`, `ena_hw.rs` | [aws-ec2.md](aws-ec2.md#ena-network-driver-and-llq) |
| Network interface registry | `netdev.rs`; `netshape.rs` (a test option that imitates a slow link) | [servers/networking.md](../servers/networking.md) |
| Intel Wi-Fi | `iwlwifi.rs`, `iwl_*.rs` | [below](#wi-fi) |
| MediaTek Wi-Fi | `mt76/`, `modules/mt7921` | [below](#mediatek-mt7921) |
| Shared Wi-Fi code | `wifi_mgr.rs`, `wifi_sta.rs`, `wifi_sae.rs`, `wifi_crypto.rs`, `wifi_frame.rs`, `wifi_ht.rs`, `wifi_pref.rs`, `wifi_sim.rs` | [below](#wi-fi), [servers/netctl.md](../servers/netctl.md) |
| Bluetooth controllers | `bt/` | [servers/bluetooth.md](../servers/bluetooth.md) |
| Intel GPU | `i915/` | [laptop.md](laptop.md#display) |
| NVIDIA GPU | `nvidia_probe.rs`, `drivers/nvidia/` | [pc.md](pc.md#nvidia-rtx-3070) |
| AMD GPU (test backend only) | `amdgpu/` | [below](#amd-gpu-userspace) |
| ACPI battery, AC, lid, backlight | `acpi_power/`, `power_sysfs.rs` | [laptop.md](laptop.md#acpi-power-battery-backlight-and-hotkeys) |
| I2C, touchpad | `dw_i2c.rs`, `i2c_acpi.rs`, `i2c_hid.rs`, `hid_desc.rs`, `hid_ptp.rs`, `i2c_i801.rs` | [laptop.md](laptop.md#touchpad-i2c-hid-precision-touchpad), [kernel/i2c.md](../kernel/i2c.md) |
| Suspend support, laptop inventory | `pci_pm.rs`, `lapinv.rs` | [pc.md](pc.md#suspend) |
| Temperature sensors | `thermal_core/`, `thermal/`, `hwmon/` | [below](#temperature-sensors-and-emergency-power-off) |
| Watchdogs | `rpi_misc.rs` (Pi), `fch_wdt.rs` (AMD) | [below](#watchdog) |
| Firmware loading | `firmware.rs` | [below](#firmware-loading) |
| SATA disks and optical drives | `ahci.rs` | [below](#ahci-sata) |
| Pi 5: SD card | `sdhci.rs`, `sdhci_blk.rs` | [raspberry-pi-5.md](raspberry-pi-5.md#sdhci) |
| Pi 5: firmware mailbox | `rpi_mailbox.rs` | [raspberry-pi-5.md](raspberry-pi-5.md#display-the-videocore-mailbox-framebuffer) |
| Pi 5: PCIe, RP1, Ethernet, USB | `brcmstb_pcie.rs`, `rp1*.rs`, `macb.rs`, `dwc3_hw.rs` | [raspberry-pi-5.md](raspberry-pi-5.md#pcie-and-rp1) |
| Pi 5: Wi-Fi | `brcmf/` | [raspberry-pi-5.md](raspberry-pi-5.md#wi-fi-cyw43455--brcmf) |
| Pi 5: GPU and display | `v3d/`, `v3d_scanout.rs`, `hvs_plane.rs`, `pi_kms/` | [raspberry-pi-5.md](raspberry-pi-5.md#v3d-gpu), [graphics/pi-kms.md](../graphics/pi-kms.md) |
| Pi 5: video decoder | `rpi_hevc/`, `kernel/src/v4l2/` | [raspberry-pi-5.md](raspberry-pi-5.md#hevc-decoder) |
| Pi 5: HDMI audio, DMA, GPIO | `hdmi_audio/`, `bcm2712_dma40/`, `bcm2712_gpio.rs` | [raspberry-pi-5.md](raspberry-pi-5.md#dma-gpio-and-hdmi-audio) |

Satellite crates:

| Crate | Path | Purpose |
|---|---|---|
| `usb` | `drivers/usb` | xHCI, mass storage and SCSI, keyboards and mice, hubs, the webcam |
| `nvidia-rm` | `drivers/nvidia` | The operating system layer under NVIDIA's OpenRM; x86_64 only, feature `nvidia` |

Cargo features of `drivers`: `rpi5` and `raspi4b` make the SD card driver the block layer;
`usb-debug` turns on xHCI tracing.

## PCI

`pci::scan()` walks the bus once and caches the result. Drivers find their device by vendor and device
ID or by class, so a driver whose hardware is absent costs one lookup.

- **x86_64.** The first 256 bytes of config space go through ports `0xCF8`/`0xCFC`; the rest through
  the ECAM window from the ACPI MCFG table. `scan()` covers PCI segment 0
  only.
- **x86_64 in a virtual machine with one root bus** scans only bus 0 and the buses behind bridges,
  because each probe of an empty slot costs two exits to the hypervisor (`[PCI] one root bus: scanned N
  of 256 buses`). `pci.scan=flat` probes every bus.
- **aarch64.** The ECAM base comes from the device tree or ACPI. The Pi 5 has none: its root complex is
  brought up by `brcmstb_pcie.rs` ([raspberry-pi-5.md](raspberry-pi-5.md#pcie-and-rp1)).

`PciFunction` gives typed access to the whole 4 KiB of config space. A BAR is sized with decoding off,
and everything is restored afterwards.

## Interrupts

Many drivers poll. The virtio network, input, entropy and sound drivers and xHCI transfers poll their
queues and, for virtio, set the PCI **Interrupt Disable** bit: a device whose status is never read
holds its line asserted, and on QEMU's aarch64 machine the four shared lines would then flood the GPU's
interrupt. Disk drivers (virtio-blk, NVMe, the Pi's SD card) wait briefly and then sleep until the
completion interrupt.

Drivers that take interrupts use `irq.rs`:

- **x86_64.** A driver gets an interrupt vector with `request_msi` or `MsixTable::request`. Legacy INTx
  is not routed (there is no parser for the ACPI routing tables).
- **aarch64.** Interrupts are GIC lines; a line can have up to four sharers (for shared PCI INTx).
  MSI and MSI-X need the GICv3 **ITS**: the kernel builds its tables (two-level device table), maps the
  device through the ACPI IORT, and delivers each vector as an LPI. A boot self-test must deliver an
  interrupt or the ITS is turned off (`[ITS] selftest failed: ITS not used`). `gic.its=0` disables it,
  `gic.its.force=1` keeps it despite a failed self-test. Without an ITS (HVF, the Pi's GICv2)
  `request_msi` returns `Unsupported` and drivers poll.
- **Handlers** run with interrupts masked. They must not sleep; they may take spin locks, wake waiters
  and queue work. A level-triggered handler must silence its device before it returns. A line on which
  nobody claims 1000 interrupts in a row is masked and logged.

`/proc/interrupts` shows the counts. The interrupt controllers themselves are in
[kernel/arch-aarch64.md](../kernel/arch-aarch64.md) and [kernel/arch-x86_64.md](../kernel/arch-x86_64.md).

## Virtio

All virtio devices are PCI devices on both architectures. Each driver negotiates `VERSION_1` and reads
the virtio capabilities itself; there is no shared transport layer yet. The disk, network and entropy
drivers accept modern and transitional device IDs. On aarch64 the launchers ask for modern-only devices
([virtual-machines.md](virtual-machines.md#why-disable-legacyon)). After a suspend to RAM each driver
sets its device up again.

## Block devices

- **`BlockDevice`** (`blockdev.rs`) is the trait every disk implements: sector size, capacity, name
  class, removable or not, read, write, flush, discard. Each device has its own lock.
- **The registry** (`blkdev.rs`) holds up to 128 disks and partitions. Whole disks are named by class
  and a letter or number (`vda`, `sda`, `nvme0n1`, `loop0`), partitions `<disk>N` or `<disk>pN`. Its
  lock is held only to copy an entry, never during I/O. Virtio disks register first, so `vda`, `vdb`,
  `vdc` are indices 0, 1, 2. A slot is reused after a disk leaves; an index is not.
- **The partition scanner** (`partscan.rs`) reads MBR and GPT (with the checksum and backup header
  checks) and gives PARTUUIDs in Linux's text form. `BLKRRPART` and `BLKPG` add and remove partitions
  at run time.
- **The Pi's SD card** is a client of the registry like every other disk, so one kernel serves the card
  and USB disks at once ([raspberry-pi-5.md](raspberry-pi-5.md#sdhci)).
- **Discard.** `BLKDISCARD`, `fstrim` and the `discard` mount option reach virtio-blk, NVMe, USB and
  loop devices (and the Pi's SD card with `sdhci.discard=1`). A discard under a mounted file system
  through the raw node is refused.
- **Counters.** `/proc/diskstats` has the Linux layout with reads, writes, discards and flushes per
  device; a whole disk includes its partitions.
- Disks send uevents and appear in `/sys/devices` and `/sys/class/block`
  ([servers/block-devices.md](../servers/block-devices.md)).

**virtio-blk** has no lock over a whole disk. Reads, writes, flushes and callers that cannot sleep each
have a lane with its own buffer, so a slow flush delays no reader. A waiter polls for
`virtio_blk.spin_us` microseconds (default 50) and then sleeps until the interrupt; after 64 sleeps
that no interrupt ended, the driver goes back to polling and says so. A write-protected disk is
read-only.

| Option | Effect |
|---|---|
| `virtio_blk.irq=0` | Never sleep, poll only |
| `virtio_blk.spin_us=N` | Poll time before sleeping (default 50) |

### NVMe

`nvme.rs` registers every namespace as `nvme<C>n<N>`.

- **Read-only unless `nvme.rw=1`.** Without it the driver sends no command that changes stored data,
  not even a flush, because the first target was a laptop whose disk holds another system. The
  controller that holds the booted root on an Amazon EBS volume is made writable automatically
  (`nvme.rw=0` prevents it), and the installer makes its target disk writable for the current boot with
  `BLKROSET`.
- **Queues.** Up to four I/O queue pairs per controller (`nvme.queues=N`), 32 commands per queue; a
  request runs on the queue of its CPU. A larger request is split into commands of up to 64 KiB queued
  together. A full queue makes callers wait.
- **Completion** is by MSI-X where the platform has it (`nvme.msix=0` polls). A lost interrupt cannot
  hang I/O: a sleeping waiter looks again after 2 ms. `nvme.spin=N` sets nanoseconds of polling before
  sleeping (default 0). Controllers with shadow doorbells use them (`nvme.dbbuf=0` turns that off).
- **Errors.** A command without completion for 30 s (300 s on Amazon EBS; `nvme.io_timeout=`) is
  aborted; if that does not help, the controller is reset and commands in flight are sent again, three
  times at most.
- The idle power state setting (APST) is turned off, because some drives fall off the bus from their
  deepest states (`nvme.apst=keep` leaves it).
- `nvme.serial=1` handles one request at a time per controller; `nvme.disable=1` skips the driver.
- Tests: `nvmeqtest.py`, `nvmemsixtest.py`, the in-guest `nvmebench`.

### AHCI (SATA)

`ahci.rs` binds PCI class 01:06:01 and serves up to 4 controllers with 32 ports each.

- **Disks** are `sda`, `sdb`, … in one series with USB disks. The disk must support 48-bit addresses.
  Native command queuing is used when both sides have it, each lane has its own 128 KiB buffer, and
  flush and TRIM are supported.
- **Optical drives** are `sr0`, … (major 11, read-only). Partitions `sr0pM` come only from a GPT, which a
  hybrid ISO has, so the live disc finds its root by PARTUUID. `BLKRRPART` and `BLKPG` are refused.
- **Interrupts** are MSI, else INTx, else polling.
- **Errors.** A failed command is tried 3 times, with a port reset (COMRESET) when needed. After a reset
  the driver checks that the same disk answers.

| Parameter | Meaning |
|---|---|
| `ahci=off`, `ahci.disable=1` | Do not start the driver |
| `ahci.ncq=0`, `ahci.irq=0`, `ahci.trim=0` | No queuing, polling only, no TRIM |
| `ahci.ro=1` | Refuse every write |
| `ahci.io_timeout=S` | Seconds before a command counts as lost (30) |
| `ahci.ready_ms=N` | How long a disk may take to become ready (10000) |
| `ahci.testerr=N` | Inject errors, for the tests |

Hot plug, port multipliers and a change of the disc are not supported. The driver has run in QEMU only,
and not with 4096-byte sectors. Suites: `ahci`, and `ahciinst` for an installation onto a SATA disk. For a
manual boot from SATA see `LEANDROS_ROOT_BUS=ahci`, `LEANDROS_ROOTFS_BUS=ahci` and the `,ahci` suffix of
`--install-target` and `--boot-disk` in the launchers. To start from a SATA disk the firmware needs a SATA
driver of its own. The ARM firmware for virtual machines has none: there add `--fw-disk=<img>`, a virtio disk
with the boot loader.

## Firmware loading

`request_firmware(path, max_len)` (`firmware.rs`) reads a whole file from the mounted root into a list
of pages, so a 63 MB image needs no contiguous memory. It works only after init has mounted the root,
from a task, and without a spin lock held. Every load logs `[FW] <path>: <n> bytes crc32=0x...`.

**Where the files come from.** Device firmware (iwlwifi, i915, Realtek, Intel and Broadcom Bluetooth,
Broadcom Wi-Fi, MediaTek) is taken from pinned Alpine `linux-firmware-*` and `bluez-firmware` packages
by `scripts/alpine_firmware.py`:

- `ports/alpine/firmware.list` names the files (`<arch> <package> <member path> <destination>`).
- `refresh` writes `firmware.lock` with a SHA-256 per package; `stage <arch>` downloads, verifies and
  unpacks only the listed files (decompressed, because the kernel loads plain files); `check` fails
  when a newer package exists.
- The licence files that upstream names for each file are staged next to it in `/lib/firmware`.

No firmware is in the repository. NVIDIA's firmware has its own script ([pc.md](pc.md#building-openrm-freestanding)).

## Kernel facilities for drivers

Drivers can use sleeping locks, semaphores, wait queues and completions (`sched::ksync`), a check that
refuses to sleep in interrupt context, kernel threads, work queues, high-resolution timers, and a
kernel address allocator with `ioremap` and `vmap` (`mm::kva`). See
[kernel/scheduler.md](../kernel/scheduler.md) and [kernel/memory.md](../kernel/memory.md).

## Wi-Fi

Three drivers share one station implementation and one connection manager (`wifi_mgr`), which
`/dev/netctl` and the NetworkManager service drive ([servers/netctl.md](../servers/netctl.md)):

| Driver | Device | State |
|---|---|---|
| `iwlwifi` | Intel 8265 (the laptop) | Works; described below |
| `brcmf` | Broadcom CYW43455 (Raspberry Pi 5) | Works; [raspberry-pi-5.md](raspberry-pi-5.md#wi-fi-cyw43455--brcmf) |
| `mt7921` | MediaTek MT7921 | Not yet run on a real card; [below](#mediatek-mt7921) |

In QEMU, `wifi_sim` stands in for a radio and its access points and runs the same station code, so the
`regress` and `net-e2e` suites cover it.

**Security.** WPA2, and WPA3-Personal (SAE with hunt-and-peck and hash-to-element, protected management
frames, a PMKSA cache). Received data frames must be encrypted as the link requires. Once WPA3 has
worked for a network, or the access point said that the transition is over, WPA2 is refused for that
network; this is stored in the profile and `netctl forget-sae` clears it. Access points may renew group
and pairwise keys on a running link.

**Choice of network.** Autoconnect prefers a usable 5 GHz network (at least -80 dBm) over a 2.4 GHz one
of the same priority (`wifi.prefer5=0` turns that off). A profile is marked as having a wrong key only
after `wifi.wrongkey_bss` different access points (default 2) said so.

### Wi-Fi: QoS, HT and Block Ack

What `iwlwifi` does on the 8265:

- **Association** with WMM and HT, and VHT at 80 MHz on 5 GHz when the access point and the card's
  regulatory data allow it. On 2.4 GHz the width is 20 MHz unless `iwlwifi.ht40_24=1`.
- **Receive Block Ack.** This card's firmware does not reorder, so the driver does, with mac80211's
  rules (a hole is given up after 100 ms). Duplicate and replay checks run after reordering.
- **Transmit aggregation.** After association the driver asks for a Block Ack session (window 64) and
  the firmware builds the aggregates.
- **Rate control** uses one ladder ordered by expected throughput and starts from the signal strength.
  It tries short guard interval and two streams, and compares the two antennas now and then.
- Changes of the access point's WMM parameters and HT operation mode in beacons are followed.

Kernel options (`[iwlwifi] QoS/HT: ...` in the boot log shows which are active):

| Option | Default | Effect |
|---|---|---|
| `iwlwifi.start=1`, `iwlwifi.mgr=1` | off | Start the driver; give it to the connection manager. `write-usb.sh` adds both for the Intel image |
| `iwlwifi.disable=1` | | Do not touch the card |
| `iwlwifi.ht=0\|wmm\|1` | `1` | Legacy association / WMM only / WMM, HT and receive Block Ack |
| `iwlwifi.ba=0` | on | Decline Block Ack sessions |
| `iwlwifi.htrate=0` | on | HT association with legacy transmit rates |
| `iwlwifi.ht40=0` | on | 20 MHz only, also on 5 GHz |
| `iwlwifi.ht40_24=1` | off | 40 MHz on 2.4 GHz when the access point offers it and no neighbour forbids it |
| `iwlwifi.vht=0`, `iwlwifi.vhttx=0` | on | No VHT; no VHT transmit rates |
| `iwlwifi.tx40=0` | on | Transmit at 20 MHz on a 40 MHz link |
| `iwlwifi.txmimo=0` | on | One transmit stream |
| `iwlwifi.txsgi=0\|1` | automatic | Never use the short guard interval / start with it |
| `iwlwifi.rscol=0` | on | Rate control does not try short guard interval or two streams |
| `iwlwifi.txstbc=0`, `iwlwifi.txldpc=0`, `iwlwifi.ldpc=0` | on | No STBC or LDPC on transmit; do not advertise LDPC receive |
| `iwlwifi.txagg=0` | on | No transmit aggregation |
| `iwlwifi.amsdu=1` | off | Transmit A-MSDU; off because it measured slower |
| `iwlwifi.txant=a\|b` | automatic | Transmit on one antenna only |
| `iwlwifi.txq_high=N`, `iwlwifi.txq_low=N` | 64, 32 | Fill levels at which the transmit queue is held and released |
| `iwlwifi.sae=0` | on | WPA2 only |
| `iwlwifi.mcast=0` | on | Do not ask the firmware to pass all multicast |
| `iwlwifi.smps=static\|dynamic` | off | The spatial multiplexing power save that is advertised |
| `iwlwifi.txpwr=max\|dB`, `iwlwifi.lqrts=1`, `iwlwifi.btcoex=wifi` | off | Diagnostics |

`/proc/net/nic` (the `wifi0` section) reports the link, and a `wlan` summary is logged every 60 s:

| Line | Content |
|---|---|
| `ht:` | Whether QoS and HT are in use, the access point's streams and aggregation parameters |
| `rx_ba:` | Receive sessions and reorder counters. Many `timeouts` mean frames lost for good, each costing 100 ms |
| `rx_quality:` | Frames from the access point, how many were retries, and its rates. Many retries point at the radio channel |
| `tx_rate:` | Our current rate, success per rate, antenna probes |
| `tx_ba:` | The transmit session, aggregates, failures; `misaligned` must stay 0 |
| `fw_stats:` | Firmware statistics: beacons, signal per antenna, channel load |
| `tx_hold:`, `txq_feed:` | Whether the transmit queue is held, and its depth |

`scripts/wifibench.py`, run on a wired machine, measures the real link (transfer each way over SSH,
ping, retries).

The simulator's options: `wifisim.ht=0`, `wifisim.ba=0`, `wifisim.reorder=0`,
`wifisim.ampdu=<hold>:<dup>:<loss>` (per mille, default `30:10:0`). `wifisimtest` is its self-test and
`wifihtbench.py` measures throughput over the simulated `wifi0`.

### MediaTek MT7921

`modules/mt7921` (`CONFIG_MT7921`, default `n`) with `drivers/src/mt76/` is a driver for the MT7921
(PCI `14c3:0608`, `14c3:7961`): firmware download, scans, and a station with WPA2 and WPA3, 20 to
80 MHz, HT and VHT, and Block Ack in both directions. **It has not run on a real card yet.**

| Option | Effect |
|---|---|
| `mt7921.sim=1` | Run against the simulator (bring-up and one scan) |
| `mt7921=1 mt7921.test=bm1\|bm2\|bm3` | On a real card, run one trial and give the card back: `bm1` chip id, `bm2` firmware and MAC address, `bm3` a listen-only scan |
| `mt7921.net=1` | Register the card as a Wi-Fi interface (x86_64) |

Missing: Wi-Fi 6 rates, 160 MHz, 6 GHz, roaming and scans while connected. The card's Bluetooth half is
a USB device of the `bt` module ([servers/bluetooth.md](../servers/bluetooth.md)). The firmware's
licence forbids linking it into a program, so it is always a separate file.

## AMD GPU userspace

There is no AMD GPU driver. On x86_64 the image has Mesa's AMD drivers (radeonsi, RADV, VA-API), and
`amdgpu.fake=1` selects a fake kernel backend for tests whose answers were recorded from a real Ryzen
7000 integrated GPU. It accepts buffers, contexts and command submissions, runs a software model of the
command streams, shares buffers between processes, and ends a submission that runs longer than 10 s.
It draws nothing. `amdgpu.uapi_log=1` logs the calls.

## Temperature sensors and emergency power-off

The thermal core (`thermal_core/`, `CONFIG_THERMAL`) keeps one registry of thermal zones and hardware
monitoring chips and serves `/sys/class/thermal` and `/sys/class/hwmon` in Linux's layout. Providers:

| Provider | Kconfig | Device |
|---|---|---|
| `coretemp` | `SENSORS_CORETEMP` | Intel CPU sensors and the `x86_pkg_temp` zone |
| `k10temp` | `SENSORS_K10TEMP` | AMD CPU sensor |
| `intel-pch-thermal` | `INTEL_PCH_THERMAL` | Intel chipset sensor |
| `acpi-thermal` | `ACPI_THERMAL` | ACPI thermal zones |
| `bcm2711-thermal` | `BCM2711_THERMAL` | Raspberry Pi SoC sensor |
| `thermal_sim` | `THERMAL_SIM` | A simulated zone for tests (`thermal.sim=1`) |

Readings are cached for 250 ms. A virtual machine has no sensors, so these directories are empty there.

**Critical temperature.** The `kthermald` thread samples every zone with a valid critical trip point
every 5 s, and every second when within 5 °C of it. Two samples in a row at or above the trip, or one
at 10 °C above it, power the machine off. Readings above 200 °C are taken as bus errors and ignored.
The power-off asks init to shut down (SIGUSR2) and the kernel powers off itself after
`thermal.emergency_ms` (default 20000) if init has not; later the power is cut without a sync. A laptop
battery at its last level uses the same path ([laptop.md](laptop.md#acpi-power-battery-backlight-and-hotkeys)).

| Option | Default | Effect |
|---|---|---|
| `thermal.crit_action=poweroff\|log` | `poweroff` | `log` only reports a critical temperature |
| `thermal.emergency_ms=N` | 20000 | Time init gets before the kernel powers off |

The Pi 5's fan and `/proc/thermal` are in [raspberry-pi-5.md](raspberry-pi-5.md#board-support-watchdog-panic-fan-identity).

## Watchdog

`/dev/watchdog` has Linux's interface (`WDIOC_*`, the magic close character `V`).

| Machine | Watchdog |
|---|---|
| Raspberry Pi 5 | The BCM2712 PM watchdog, on by default (`wdt.off=1`) |
| AMD desktops | The FCH watchdog, with `wdt.fch=SECS` (at least 10 s) or during a `trial.deadline=MIN` trial |
| Others | A software watchdog thread that restarts the machine |

- The kernel feeds the watchdog until userspace first opens the device. Then `/bin/wdtd` does (60 s
  timeout, a ping every 10 s, supervised by init). `wdt.user=0` removes the device and leaves the
  feeding to the kernel.
- `wdtd` pings only while the disk answers: every 30 s it writes to `/var/lib/wdtd/alive` and reads
  back from the disk. A full disk or a read-only mount does not stop the pings; an I/O error or a hang
  does. This is a good sign that the disk lives, not a proof.
- The kernel stops feeding when userspace misses its timeout, when a busy CPU takes no timer tick for
  45 s, when an idle CPU does not answer for as long, or when an unconfirmed tryboot trial passes its
  deadline by 60 s. The log is flushed first.
- A shutdown that hangs is cut off after 5 minutes.
- After a reset by the FCH watchdog, `WDIOC_GETBOOTSTATUS` reports it.

Stalls are reported in the kernel log by the hung-task detector and `[WDOG]` lines
([development/debugging.md](../development/debugging.md)). Suite `wdt`.

## Rules every driver follows

Each rule comes from a fault that cost days:

- **Bound every wait** with a deadline on the monotonic clock, never a bare loop or a loop count, and
  name the stage in the timeout message.
- **Never yield while the caller may hold a spin lock.** System calls can run with interrupts masked; a
  driver that yields in the middle of block I/O can park a lock holder and stop every CPU. Poll in a
  window that lets the timer tick run, or use a sleeping lock.
- **Keep big structures off the stack.** Kernel stacks are 128 KiB without a guard page, and
  `Box::new(Big::new())` builds the value on the stack first. Build in place and fix sizes with
  compile-time checks. `scripts/check-stack-frames.py` fails the build above 48 KiB per frame.
- **Give a device only DMA-safe memory**: a `DmaBuf` (aligned, zeroed, below 4 GiB when the device
  needs it), never a stack buffer or a caller's buffer. Never free a buffer the device can still reach;
  after a timeout, stop the device's DMA first.
- **Clean and invalidate caches for devices that are not cache-coherent** (`dc civac`). On x86 and QEMU
  DMA is coherent; on the Pi 5 it is not.
- **On aarch64, access device registers with one plain `ldr` or `str`.** HVF cannot emulate other
  forms, and `read_volatile` can compile to one of them.
- **Stop every bus master before a kexec.** The next kernel reuses the memory.
- **Restore what a probe changes.** A probe that runs on every boot must be invisible when the hardware
  is absent.
- **Diagnostics are off by default,** and the text and numbers of one line go the same console route
  ([pc.md](pc.md#the-phantom-input-that-was-not-input)).

## Limitations

- No shared virtio transport; each driver reads the capabilities itself.
- No legacy interrupt routing on x86_64; MSI on aarch64 only with the GICv3 ITS.
- No IOMMU support: DMA addresses are physical addresses.
- No UAS for USB storage.
- Hardware without a driver: AMD GPUs, Thunderbolt, the laptop's fingerprint reader, HDMI and
  DisplayPort audio on the laptop.

## Code and tests

- Crate roots: `drivers/src/lib.rs`, `drivers/usb/src/lib.rs`, `drivers/nvidia/src/lib.rs`;
  modules in `modules/`.
- Host tests are crates next to the drivers, `drivers/<name>-tests` (for example `partscan`, `r8169`,
  `e1000e`, `ena`, `iwlwifi`, `mt7921`, `i915`, `amdgpu`, `acpi-aml`, `hid-desc`, `thermal`, `k10temp`,
  `pch-thermal`, `fch-wdt`, `uapi`, `iostats`, `flush`, and the Pi ones) and `drivers/usb/msc-tests`.
  Run them with `cargo test` and an explicit host `--target`; the `hostunit` suite runs them on the
  farm.
- In a guest: `lsblk`, `lsusb`, the `regress` suite, `disktester` (loop devices, GPT, `BLKPG`), and the
  `ktest=` boot self-tests. See [development/testing.md](../development/testing.md).

## See also

- [README.md](README.md): all targets
- [virtual-machines.md](virtual-machines.md): the devices these drivers serve in QEMU
- [pc.md](pc.md), [laptop.md](laptop.md), [raspberry-pi-5.md](raspberry-pi-5.md), [aws-ec2.md](aws-ec2.md): the drivers on real machines
- [kernel/modules.md](../kernel/modules.md): loadable drivers
