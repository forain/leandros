# Raspberry Pi 5

LeandrOS runs on a real Raspberry Pi 5 (BCM2712, four Cortex-A76 cores) from its SD card: the firmware
loads the kernel, the root is F2FS on the card, and the COSMIC desktop renders on the V3D GPU on an HDMI
monitor. Ethernet, Wi-Fi, USB, Bluetooth, HDMI audio, hardware HEVC decode and (in a `CONFIG_KVM` build)
KVM work. This page says how to build for the board, prepare and update a card, and which driver and
option belong to which device. Bluetooth has its own page: [servers/bluetooth.md](../servers/bluetooth.md).

## Status

| Area | State |
|---|---|
| Boot to a login over serial, SSH or the desktop | Works |
| SD card (SDHCI), F2FS root | Works: UHS-I SDR104, ADMA2 multi-block with CMD23, sleeping interrupt wait ([SDHCI](#sdhci)). A card that is not LeandrOS's own is never written ([SD write lock](#sd-write-lock)) |
| PCIe (`pcie2`) and RP1 | On by default; `pcie.rpi5=0` opts out |
| Ethernet (RP1 Cadence GEM, `eth0`) | Works at 1000M |
| USB (RP1 DWC3, two xHCI controllers) | Works |
| Wi-Fi (CYW43455 over SDIO, `wifi0`) | Works: WPA2 and WPA3-SAE, host 4-way handshake |
| Bluetooth | `/dev/hci0`; see [servers/bluetooth.md](../servers/bluetooth.md) |
| V3D 7.1 GPU | Mesa `v3d` (GLES) and `v3dv` (Vulkan); `V3D` builds as `y`, `m` or `n` |
| Display | HVS zero-copy flips at 60 Hz. With `pi.kms=2` (opt-in): EDID modes, modesets up to 4K@30, hotplug, planes, HDMI1 as a second output. The monitor must be attached before power-on |
| HDMI audio | PipeWire backend on HDMI0; the stream runs, but audible output is not confirmed (the test monitor has no speakers) |
| HEVC decode | `/dev/video19` (stateless) and `/dev/video20` (stateful); 10-bit is opt-in |
| KVM | Works with a `CONFIG_KVM=y` kernel: EL2 (VHE), GICv2 vGIC, live migration |
| Watchdog, panic reset, fan, RNG, RTC, thermal | Work |
| Kernel updates | Over the network by `kexec`, or to the card with tryboot A/B slots |
| SMP | Four cores through PSCI; a kexec keeps all four |

## Building

```sh
./scripts/build-all.sh --arch aarch64 --rpi5
```

The `rpi5` feature selects the BCM2712 UART, GIC and memory map and links the direct-boot kernel at
**`0x00200000`**, the address the Pi firmware loads it to. `build-all.sh` derives the linker script from
`linkers/aarch64-direct.ld` (only `KERNEL_PHYS` differs from QEMU virt's `0x40080000`) and produces the
flat image `target/final-aarch64/kernel-direct.bin` with `llvm-objcopy` or `rust-objcopy`; it warns
loudly when neither is found.

`--rpi5` (and `--raspi4b`) overwrite the shared `leandros-limine-aarch64.img` with a board kernel. That
image prints nothing at all on QEMU `virt` (it faults on the BCM UART address), so when an aarch64 QEMU
boot is silent, rebuild without `--rpi5` first.

For KVM build with `--kconfig kvm` ([KVM on the Pi](#kvm-on-the-pi)).

## Preparing an SD card

`scripts/prepare-rpi5-sdcard.sh` wipes a card and creates an MBR with a 512 MiB FAT32 boot partition
(`RPI5BOOT`) and a type-`0x83` F2FS root partition that fills the rest, populated by
`scripts/mkfs-f2fs-populated.py` with the same userland as the QEMU disks. It runs on Linux and macOS.

```sh
# The firmware loads the flat kernel image directly
sudo ./scripts/prepare-rpi5-sdcard.sh --boot-mode direct /dev/mmcblk0   # /dev/diskN on macOS
# The firmware loads RPI_EFI.fd, which starts Limine, which loads kernel.elf and the initrd
sudo ./scripts/prepare-rpi5-sdcard.sh --boot-mode limine /dev/mmcblk0
```

| Option | Meaning |
|---|---|
| `--boot-mode direct\|limine` | Required |
| `--firmware-dir DIR` | Take `start4.elf` and `fixup4.dat` from a local copy. Otherwise they are downloaded once from the Raspberry Pi firmware repository and cached; they are not in this repository |
| `--wifi-ssid NAME`, `--wifi-psk FILE` | Write Wi-Fi credentials into the root. The SSID is case-sensitive and is never guessed from the file name |
| `-y` | Skip the confirmation |

The script refuses nonexistent disks, partitions and the root disk, and otherwise asks you to type the
device name. Device numbers move between sessions, so look the card up (`lsblk`, `diskutil list external`)
right before each run.

The kernel finds its root on the card as the partition with the F2FS magic.

### What the direct-boot `config.txt` says, and why

The release images use the same settings, from `scripts/release/rpi5/config.txt`.

| Setting | Why |
|---|---|
| `kernel=kernel.img`, `arm_64bit=1` | The firmware does not parse ELF: it copies the file and jumps to its first byte, so the card carries the flat image |
| `kernel_address=0x200000` | The VideoCore loads only into low memory; `0x40080000` is refused before the file is read |
| `initramfs initrd.cpio 0x10000000` | Same rule; must match `INITRD_PHYS` in `kernel/src/main.rs` |
| `enable_uart=1` | Serial console on the debug connector |
| `uart_2ndstage=1` | The bootloader reports every load, which shows a refused one |

## The release images

A release has three images for the Pi 5. Write one to a card or stick; none has started on a real board yet.

| Image | Written | Packed (`.xz`) | Contents |
|---|---|---|---|
| `usb` | 3313 MiB | 371 MiB | Live desktop with the installer on it; the stick is never written |
| `sd-text` | 1205 MiB | 81 MiB | Installed system, text mode only |
| `sd-desktop` | 4673 MiB | 576 MiB | Installed system with the COSMIC desktop |

- **Build one:** `scripts/release/rpi5-image.sh --variant usb|sd-text|sd-desktop --version V --out DIR`.
  Options, checks and the measured sizes are in
  [`scripts/release/rpi5/README.md`](../../scripts/release/rpi5/README.md).
- **Layout:** an MBR, a 512 MiB FAT32 boot partition `RPI5BOOT` and an F2FS root. The root is found by
  `PARTUUID=<disk signature>-02`, so two media written from the same image must not be in one board
  together.
- **Size:** the root does not grow. The rest of the card stays unused until a later version offers to
  extend it on first boot.
- **Installer:** from the stick to an SD card or another USB disk, see
  [the installer](../userland/installer.md#raspberry-pi-5).
- **Kernel:** one kernel for card and stick. There is no driver for an NVMe HAT.
- **Text image:** built with `LEANDROS_IMAGE_PROFILE=text` and `scripts/release/text-profile.txt`. More
  programs can be added later with `apk add`.
- **Passwords:** the default passwords are not accepted over the network. The text image asks for a new one
  at the first console login; the desktop image does not ask, so change it with `passwd`.
- **Identity:** an image holds no ssh host key, machine id or network settings; they are made on first boot.

How a release is made: [development/releases.md](../development/releases.md).

## Updating the kernel on a prepared card

There are three ways, from the most convenient to the most basic:

1. Over the network with `kexec`: [Updating a running Pi over the network](#updating-a-running-pi-over-the-network).
   This never changes what the firmware boots.
2. To the card from the running system, with a trial boot and rollback:
   [Card kernel slots and dual boot](#card-kernel-slots-and-dual-boot).
3. By hand, with the card in the build host. Only the FAT partition changes:

   ```sh
   cp target/final-aarch64/kernel-direct.bin /Volumes/RPI5BOOT/kernel.img   # macOS mount point
   ```

Do not use `scripts/deploy-rpi5.sh` on a direct-mode card: it copies an ELF as `kernel.elf` and rewrites
`config.txt` to point at it, which the Pi 5 firmware cannot boot.

## The serial console

The console is the 3-pin JST debug connector (BCM2712 `uart10`, physical `0x10_7D001000`), 115200 8N1,
driven by `arch/aarch64/src/uart.rs`. It is not the GPIO 14/15 UART, which sits inside RP1 behind PCIe
and comes up too late. Any 3.3 V USB serial adapter works.

The driver keeps the divisors the firmware programmed (`IBRD=24, FBRD=0`, a UART clock near 44.2 MHz)
instead of computing them: neither the device tree's clock nor QEMU's 48 MHz is right for this port.

Five `Ctrl-]` in a row or a BREAK on the console reset the board.

## How the Pi boots

1. Boot ROM, then `start4.elf`, then `config.txt`: the firmware loads `kernel.img` at `0x200000` and the
   initrd at `0x10000000`, and passes the BCM2712 device tree.
2. The entry stub (`_start`, at image offset 0) leaves EL2 for EL1 (or keeps EL2 in a KVM build), builds
   early page tables, enables the MMU and the caches and enters `kernel_main`.
3. `kernel_main` installs the exception vectors before its first device access, so a wrong address gives
   an `ESR`/`FAR` line instead of silence.
4. The GIC-400 is driven as GICv2 (GICv3 detection is compiled out of Pi builds). The watchdog is armed,
   the mailbox framebuffer requested, PCIe and RP1 brought up by the board code (no ECAM), and the SD
   card probed.
5. Init mounts the F2FS root, calls `pivot_root`, and starts the serial getty, the network and, when a
   GPU is found, the greeter. Init runs `/bin/gpu-env` first (at most 120 s, `dm.precheck=0` skips it);
   without a GPU it prints a `NO GPU` banner once and does not start the greeter.

The boot log has one line about what the firmware did: `[pifw] firmware boot: partition=N tryboot=0|1
pm_rsts=0x..`, taken from the `/chosen/bootloader` node. A kernel started by kexec has no such line.

The generic parts are in [kernel/boot.md](../kernel/boot.md) and
[kernel/arch-aarch64.md](../kernel/arch-aarch64.md).

## Bring-up: six bugs QEMU could not show

The direct-boot path worked under QEMU and failed on the board in six places. Each is something an
emulator does not model, and each fix is a property of the code that must not be undone:

| # | Bug on the board | Why QEMU hid it | What the code does now |
|---|---|---|---|
| 1 | `_start` was not at image offset 0 | `-kernel` loads the ELF and jumps to `e_entry`; the Pi jumps to byte 0 of a flat image | `KEEP(*(.text.boot))` comes first in the linker script |
| 2 | `kernel_address=0x40080000` cannot be loaded | That is QEMU virt's RAM base | Kernel at `0x200000`, initrd at `0x10000000`, both below 1 GiB |
| 3 | Early page tables covered 0 to 4 GiB, with 0 to 1 GiB as device memory; the board has up to 16 GiB | QEMU virt's memory map | Normal memory up to 16 GiB; device blocks for `uart10`, GIC and SDHCI |
| 4 | UART divisor computed from the wrong clock | Model clocks are whatever the model says | The firmware's divisors are kept |
| 5 | Caches were never enabled, so `LDXR`/`STXR` never succeeded and the first spin lock hung | TCG implements exclusives without caches | `SCTLR_EL1.C` and `.I` are set |
| 6 | The page-table walker was declared non-cacheable, so it read stale zeros for every mapping made after the caches came on | TCG has no caches | `TCR_EL1 = 0x2B5103510`: write-back, inner-shareable walks |

The aarch64 `--direct` boot under QEMU is the only emulated path through this entry stub (Limine
branches around it). QEMU proves the logic; only the board proves load addresses, clocks, caches and
DMA coherency.

**When a card does not boot:**

- Boot the stock `kernel_2712.img` once. It checks the cable, the connector, the baud rate, the card and
  the firmware together.
- A `Loading '<file>'` line from the bootloader with no `Read <file> bytes` line after it is a refused
  load (wrong address); the file's contents make no difference.
- After SD errors, write the card again before looking further up. A file system that still mounts can
  have broken directories.

## SDHCI

`drivers/src/sdhci.rs` drives the SD card on `mmc@fff000` (`brcm,bcm2712-sdhci`, physical
`0x10_00fff000`) in 4096-byte blocks. `drivers/src/sdhci_blk.rs` registers the card with the block
registry, beside USB disks:

| Node | What it is | Writes |
|---|---|---|
| `vdb` | The F2FS root of our own card | Yes, through the file system |
| `vdc` | The boot FAT | Only through a `BLKWRWIN` window |
| `vdd` | A home partition (type `0x83`, F2FS label `leandros-home`), only on the card the system runs from | Yes |
| `mmcblk0`, `mmcblk0pN` | The whole card | Own card: only through a window. Foreign card: only after `BLKROSET` 0 |

`root=LABEL=leandros-root` takes the SD card if it is ours, else a USB disk. `root=PARTUUID=` picks one disk
exactly: a stick that has to start beside a LeandrOS card needs it, and the card then counts as foreign and
is protected. As a module (`sdhci` `=m`) the driver has no discard and no `BLKROSET`, so a foreign card
stays read-only; a root on it has only been tested in QEMU.

The card is identified at about 390 kHz, then:

1. **UHS-I.** Power-cycle the card at 3.3 V, `ACMD41` with S18R, `CMD11` voltage switch through the
   `vqmmc` regulator GPIO, `CMD6` to SDR104 (or SDR50), `CMD19` tuning, then a verify read. A failure
   after `CMD11` power-cycles the card and falls back to step 2. This is the sequence of Linux's
   `sdhci-brcmstb`.
2. **3.3 V high speed** (the fallback, and the path on QEMU `raspi4b`): 4-bit bus, clock steps and
   `CMD6` high speed. Every step reads sector 0 again and compares it with the copy taken at the slow
   clock, because a controller that runs faster than it reports gives no error. Negotiation only reads.

Requests then run as multi-block transfers through ADMA2 and wait for the interrupt asleep. Every
feature has a switch; a failure falls back one level (ADMA to PIO, multi-block to single sectors,
interrupt to polling), and three failures of a kind turn that feature off until the next boot.

| Option | Default | Meaning |
|---|---|---|
| `sdhci.uhs=0` | on | Stay at 3.3 V high speed |
| `sdhci.multi=0` | on | One sector per command. `sdhci.multitest=1` compares single and multi-block reads at probe |
| `sdhci.dma=0` | on | PIO instead of ADMA2. ADMA2 uses one bounce buffer below 4 GiB and up to 512 KiB per command; it is proven at probe by reading 16 sectors both ways |
| `sdhci.cmd23=0` | on (Pi 5), off (Pi 4; `=1` turns it on) | Open-ended transfers stopped by CMD12 instead of announcing the length with CMD23 |
| `sdhci.irq=0` | on | Poll instead of waiting for the interrupt (SPI 273) |
| `sdhci.sleep=0` | on | Park in `wfi` instead of sleeping the task |
| `sdhci.route=0` | on | Keep the interrupt on the boot CPU |
| `sdhci.spin_us=N` | 50 | Poll window before sleeping |
| `sdhci.verify=1` | off | Read every multi-block request again and compare; repairs and logs differences. At least halves the speed. `=inject` shifts one read on purpose |
| `sdhci.discard=1` | off | Erase free blocks for `fstrim` and the `discard` mount option, inside the root file system only. Not yet run on a real card |
| `sdhci.rw=0`, `sdhci.trust=`, `sdhci.expose=ro` | | Write policy, see [SD write lock](#sd-write-lock) |
| `sdhci.fail=inject\|inject2\|status`, `sdhci.rderr=N`, `sdhci.sdtest=<MiB>` | off | Test hooks: cut a transfer halfway, fail reads, run a speed and readback test in the scratch area |

**Why CMD23 is the default.** One card on one Pi 5 (SDR104) returned wrong data for open-ended reads
now and then, with no error: part of the request held the data from 2 KiB further on. Linux on the same
board saw the same with open-ended reads and never with CMD23. CMD23 needs a card that has it (SCR) and
a version 3.00 controller, and two card models that Linux lists as hanging with it stay on CMD12. If the
log warns that CMD23 is not in use, boot with `sdhci.verify=1` or use another card. Files written by a
LeandrOS that read open-ended may have been copied from a wrong read; a file system check does not find
that, only checksums do.

**Errors.** The driver checks the card's answer to each read and write command, to CMD12 and to a CMD13
after each write. A failed request resets the command and data lines and is done again without DMA,
then sector by sector. The controller is serialised by one sleeping lock; a request that cannot get it
within 20 s fails with `EIO`. Panic, reboot and kexec flushes never sleep.

**Speed.** With 512 KiB requests the raw card measures 72 MB/s write and 89 MB/s read, against 74 and 94
for Linux on the same board.

**`/proc/leandros_sd`** shows the write policy (below), the mode (`dma=`, `cmd23=on|no-card|scr-error|quirk|host|off`),
failure counters (`dma_fails`, `card_errors`, `flush_fails`, `verify_bad`), interrupt and sleep
statistics and per-phase times of ADMA requests. `/proc/diskstats` counts the card as `mmcblk0` in the
Linux layout.

## SD write lock

The SD driver writes only to a card that is LeandrOS's own. At probe a pure, host-tested policy
(`rpi_misc_logic::sdgrant`) grants writes only when the card carries an F2FS root with the volume label
`leandros-root`. Anything unreadable denies. Every write passes that one gate.

- A **locked** (foreign) card exposes no partitions; `sdhci.expose=ro` registers them read-only for
  inspection. The grant is dropped when the card is replaced.
- `sdhci.trust=` grants a card without the label (logged); `sdhci.rw=0` withholds the grant.
- The **boot FAT** and the whole-card node (`/dev/mmcblk0` and its partition nodes) are read-only unless
  a `BLKWRWIN` write window covers the write, and a window opens only on the own card. Raw writes over
  the mounted root are `EBUSY`. This is how `espctl pi` changes the boot partition without mounting it,
  and how `e2fsprogs` tools work through `espctl`'s `blkwin`.
- **Installing onto a foreign card:** `BLKROSET` 0 on `/dev/mmcblk0` (needs `CAP_SYS_ADMIN`) opens it for
  writing and `BLKRRPART` then makes its partitions. It closes with `BLKROSET` 1, another card or a
  restart, and is refused for the card the system runs from. With `sdhci.rw=0` it never opens.
- `/proc/leandros_sd` reports `state=granted|locked|locked-ro-exposed|unprobed`, the reason, `own` or
  `foreign`, `whole=none|window|rw|ro` for the whole-card node, the granted range and `writes_issued` / `writes_refused`.

## Card kernel slots and dual boot

A `kexec` update never changes what the firmware boots, so a power cycle returns to the card's
`kernel.img`. To change the card's kernel safely there is a second flow on the firmware's **tryboot**
feature: stage a kernel in a slot, boot it once as a trial, and commit it only when it works.

```sh
python3 scripts/remote.py pi-card setup      # once: adds slots/, tryboot.txt, cmdline_try.txt
python3 scripts/remote.py pi-card stage      # write kernel and initrd into a slot, verify
python3 scripts/remote.py pi-card try        # reboot into the trial
python3 scripts/remote.py pi-card commit     # make the slot the default (or: abort, rollback)
```

- **Host** (`scripts/pi_card.py`; `--dry-run` previews). Nothing reaches the card unless the build is a
  self-contained rpi5 direct-boot kernel that the Pi has already run through `pi-deploy`.
- **Card** (`espctl pi ...`, `userland/espctl/src/picard.rs`). The boot FAT is not mounted. Every write
  is a raw sector write on an allowlist, ordered so that a power cut at any point leaves a bootable
  card. `setup` never touches `config.txt` or `kernel.img`; `commit` copies the one differing sector of
  `tryboot.txt` into `config.txt`, so `os_prefix=slots/sN/` becomes the default.
- **Kernel** (`kernel/src/tryboot.rs`). `reboot tryboot` sets the firmware's reboot flag. The trial's
  `cmdline_try.txt` carries `leandros.tryboot=1`; a trial boot then reboots plainly after
  `tryboot.deadline=<seconds>` (default 900) unless it is confirmed with `reboot tryboot-commit`. A
  plain reboot boots the good slot. `/proc/tryboot` shows `state=off|armed|held|confirmed`,
  `deadline_s`, `left_s` and `holds`.
- A kernel started by **kexec** ignores an inherited `leandros.tryboot=1` and never arms the deadline
  (suite `kexectryboot`).
  `scripts/pi_trial_kexec_check.py` checks on a Pi that a kexec out of an uncommitted trial leaves the next boot untouched.
- The deadline is a LeandrOS thread, not a firmware timer. It does not run while another system is up.

**Dual boot.** `reboot [N] [tryboot]` follows Raspberry Pi OS: a leading number is a one-time boot
partition, and `tryboot` without a number means partition 1. On a card whose `autoboot.txt` points at
another system, that system runs `reboot 1` to enter LeandrOS and LeandrOS runs `reboot 3` (the other
system's partition) to go back.

### Other boot media

- **USB root.** The normal `--rpi5` kernel finds its root by `PARTUUID` on a USB stick.
  `scripts/write-usb-rpi5.py` writes the stick (root, a home volume, a raw log partition) and refuses
  anything that is not a whole, unmounted USB disk of the confirmed size.
- **A Batocera card.** `scripts/stage-batocera-rpi5.sh` adds a `leandros/` folder and a `tryboot.txt` to
  a Batocera Pi 5 boot partition (dry run unless `--apply`; `--rollback` removes exactly those two), so
  that Pi can boot LeandrOS for a trial without changing its own system.

## Display: the VideoCore mailbox framebuffer

The Pi 5 firmware publishes no `simple-framebuffer` node and `config.txt` cannot make it. The boot
console therefore asks the VideoCore for a framebuffer through the mailbox property interface
(`drivers/src/rpi_mailbox.rs`, mailbox at `0x10_7C01_3880`, channel 8):

- The surface is requested with twice the physical height (for panning) and falls back to a plain one.
- It is mapped at its own virtual address (`0xFFFF_A000_0000_0000`) as non-cacheable memory, and cleaned
  with `dc civac`, because the scanout engine is not coherent with the CPU caches.
- HDMI must be plugged into HDMI0 at power-on: the firmware probes only then. Without a monitor the
  boot continues on serial.

On the serial console, `[MBOX] fb code=0x80000000` means success; `alloc_bus=0x00000000` or
`code=0xE0000003` means the firmware declined, and `TIMEOUT` that the VideoCore is silent.

All firmware property calls (clocks, power, reboot flags, throttling) go through the same module, one
message at a time with a 1 s limit. When the firmware stops answering, one `[MBOX] firmware stopped
answering` line is logged, later calls fail at once, and a probe goes out every 1 to 60 s until
`[MBOX] firmware answers again`. The first line is followed by the last 8 answered messages (tag, time taken, age). `mbox.dead=<start s>[,<length s>][,take]` simulates that for tests.

The BCM2712 has no 2D engine, so console text is drawn by the CPU; see
[graphics/console.md](../graphics/console.md).

## V3D scanout and the HVS

Mesa's `v3d` is a single-device driver: a scanout surface is a v3d buffer whose GEM handle goes straight
to `ADDFB2`. `drivers/src/v3d_scanout.rs` is the KMS backend for such buffers. A present first waits
for the buffer's last GPU job, then hands it to one of these sinks:

| Sink | When | What it does |
|---|---|---|
| `pi_kms` | `pi.kms=1` or `2` | The display driver below |
| `HvsPlane` | Default, when the firmware's HVS channel 0 runs a matching one-plane list; `hvs.plane=0` opts out | Zero-copy scanout, paced by vblank |
| `FwCopy` | Fallback for a frame the plane cannot show | A copy into the firmware framebuffer; needs a monitor at power-on |
| `Headless` | `v3d.headless=WxH` | A RAM surface: `/proc/v3d_headless` has the frame count and CRC, `/proc/v3d_headless_fb` the pixels (raw XRGB8888). A compositor can run on the real GPU without a monitor |

With no sink, `ADDFB2` of a v3d buffer fails.

**The HVS plane** (`drivers/src/hvs_plane.rs`, D0 stepping). The driver copies the firmware's display
list into a free slot, changes only the address and pitch, and points `DISP0_LPTRS` at it once per flip.
The firmware's own list is never overwritten and is restored on a VT switch, panic or kexec. A buffer
is scanned out only when it matches the firmware plane (same size, XRGB8888, 16-byte aligned). If the
takeover fails, the copy sink takes over (`[hvs] plane off, falling back to the copy sink`).

A page-flip event completes when the HVS runs the new list. The driver learns the vblank phase from the
latches it sees (the real frame period is about 16.683 ms) and polls a small window around each
predicted boundary.

**`/proc/leandros_hvs`** (write `reset` to zero it): `flips`, `waits`, `busy_refused`, `events`,
`missed` (events more than a frame late), lateness histograms, `frame_period_ns`, `fence_wait_ns`, and
`pikms:` lines when that driver runs.

**The desktop.** `ports/greetd/data/gpu-env` selects the v3d path when `/bin/gpuprobe gl` renders on a
hardware renderer and the Broadcom Vulkan driver is in the image. GL is native `v3d`; wgpu clients use
Vulkan (`v3dv`), because wgpu's GLES backend needs features v3d lacks. See
[graphics/mesa.md](../graphics/mesa.md) for the Mesa patches (display fd on the single device, limits
for 4K). An idle desktop holds 60 Hz with no missed flip.

## Pi KMS (`pi.kms`)

`drivers/src/pi_kms/` is a display driver for the BCM2712 HVS, pixelvalves and HDMI encoders, written
from Linux's `vc4`. It is off by default and works on the D0 stepping only (otherwise it logs `adopt
refused`). The full description is in [graphics/pi-kms.md](../graphics/pi-kms.md).

| `pi.kms=` | What it does |
|---|---|
| `0` (default) | Off: the `HvsPlane` sink above |
| `1` | **Adopt.** The firmware's mode stays; the driver owns only the display list of HDMI0 and flips by writing a new list |
| `2` | **Modeset.** Adds EDID over DDC, the monitor's mode list, modesets, hotplug, overlay and cursor planes, and HDMI1 as a second output |

The options of level 2 (`pi.kms.mode=`, `pi.kms.hpd=`, `pi.kms.crtcb=` and the others), the rules for the
two HDMI ports, planes, hot-plug and the tests are on [graphics/pi-kms.md](../graphics/pi-kms.md). HDMI0 is
connector `HDMI-A-1`, HDMI1 is `HDMI-A-2`.

## HEVC decoder

The Pi 5 has one hardware video decoder, for HEVC. H.264, VP9 and AV1 are decoded in software, so
YouTube, which serves those, is software decode on this board. `CONFIG_RPI_HEVC=y` is set in
`configs/rpi5_defconfig`. The V4L2 side is described in [graphics/v4l2-hevc.md](../graphics/v4l2-hevc.md).

| Node | Kind | Used by |
|---|---|---|
| `/dev/video19` + `/dev/media2` (`rpi-hevc-dec`) | Stateless (request API), as on Linux; SAND (NC12) frames | `ffmpeg -hwaccel drm` |
| `/dev/video20` (`rpi-hevc-dec (stateful)`) | Stateful: HEVC in, NV12 out; up to eight open decoders | FFmpeg `hevc_v4l2m2m`, Firefox |

| Option | Default | Meaning |
|---|---|---|
| `hevc.v4l2=0` | on | No video nodes |
| `hevc.main10=1` | off | 10-bit streams on the stateless node (NC30) |
| `hevc.main10=2` | off | Also on the stateful node (P010). Without it a 10-bit stream is refused at format negotiation, which makes players fall back to software |
| `hevc.zerocopy=1` | off | Decode straight into the capture buffers |
| `hevc.reset=1` | off | After a timeout, go on once the decoder reports that the job ended. By default the decoder stays off after a timeout |
| `hevc.probe=1`, `hevc.test=intra\|ipp\|bpyr\|all`, `hevc.trace=1` | off | Probe, in-kernel decode of embedded clips, per-picture trace |

The core (`drivers/src/rpi_hevc/`) checks the stream parameters against H.265 before the hardware sees
them, parses with `lib/hevcparse`, and serialises both nodes with one lock; one interrupt (SPI 98) ends
a job. A kexec is refused after a job that had to be given up.

The aarch64 image carries FFmpeg with the Raspberry Pi patches (the `rpi-ffmpeg9` package), which
Firefox loads as `libavcodec.so.63` to get DRM_PRIME frames. Decoded frames match software decode
bit for bit over a matrix of streams up to 2160p.

## PCIe and RP1

USB, Ethernet, the GPIO UART, the fan and the LEDs sit in the RP1 south bridge behind the BCM2712
`pcie2` root complex. `drivers/src/brcmstb_pcie.rs` (sequencing in `brcmstb_hw.rs`, host-tested) trains
the link and `rp1.rs` probes the bridge. All RP1 devices register only through `rp1::probe`, which runs
only when the link is up.

| Option | Default | Meaning |
|---|---|---|
| `pcie.rpi5=0` | on | No PCIe, so no RP1 devices (`[pcie] off (pcie.rpi5=0)`) |
| `pcie.stop=N` | | Stop after bring-up stage N (each stage is named on the UART before its first access) |
| `pcie.reuse=1` | off | Reuse a link the previous kernel left up |
| `pcie.early_reset=0` | on | Skip the reset of `pcie2` at the start of a kexec'd kernel |
| `rp1.irq=1` | off | RP1 interrupts |

Rules the code follows, each learned on the board:

- The firmware hands over with the controller in reset. While the bridge reset is asserted, only the
  reset block is touched; any other register access never returns.
- Config space is written in whole 32-bit words. Narrower writes did not land, which left BARs unplaced
  and bus mastering off.
- RP1's maximum payload and read request sizes follow the root port.
- **No bus master survives a kexec.** Each DMA engine is stopped at its own registers (RP1 Ethernet,
  both xHCI controllers, dma40), then `pcie2` is cut with PERST# and a bridge reset
  (`[kexec] quiesced: dma40 xhci0 xhci1 gem pcie-perst`), and the next kernel resets it early.

RP1 clocks (`rp1_clk.rs`: PLLs are read, never reprogrammed), RP1 GPIO (`rp1_gpio.rs`), the PWM fan, the
ACT and PWR LEDs and the power button hang off the same probe.

### Ethernet (GEM / macb)

`drivers/src/macb.rs` (`macb_hw.rs`, host tests in `drivers/macb-tests`) drives the Cadence GEM in RP1
with the BCM54213PE PHY and registers `eth0`.

- Descriptor rings are non-cacheable, because the board's DMA is not coherent; `macb.dma=n` selects the
  ring mapping explicitly. The kexec device tree carries the non-coherent mode.
- A stopped transmitter is recovered by a watchdog (`macb.fix1=0` disables it). `macb.burst=` and
  `macb.mps` are tuning options, `macb.attach=direct` a bisect option.
- 512 receive buffers. `/proc/net/nic` shows the hardware counters.
- MACVLAN links need `net.rxall=1` (off by default, not yet tried on the board).

Bulk send speed depends on TCP congestion control in the network stack (`tcp.cc=`, default `cubic`);
see [servers/networking.md](../servers/networking.md).

### USB (RP1 DWC3)

`dwc3_hw.rs` and `rp1_usb.rs` put RP1's two DWC3 cores into host mode, turn VBUS on (RP1 GPIO 42) and
hand each to the xHCI driver with a DMA offset, because RP1 sees system RAM at a different bus address.
DMA buffers are non-cacheable. A failed endpoint is recovered by disabling its slot, not the
controller.

## Wi-Fi (CYW43455 / brcmf)

The on-board CYW43455 sits on the second SDIO host and is driven by `drivers/src/brcmf/` (host tests in
`drivers/brcmf-tests`; also builds as a module). It is `wifi0` under the same radio manager as the other
Wi-Fi drivers: `/etc/leandros/wifi.conf`, `netctl` profiles, `wifiscan`, `/proc/net/wifi`. The firmware
files (`cyw43455-sdio.bin`, CLM, NVRAM) come from Alpine's `linux-firmware-brcm` and `-cypress`
packages.

How it works:

- **The host runs the 4-way handshake.** The firmware has no built-in supplicant, so
  `wifi_crypto::Supplicant` (shared with iwlwifi) answers the EAPOL frames and installs the keys. The
  key type is chosen from the access point's RSN element: SHA-256 keys (AKM 6) if offered, else WPA2
  with management frame protection where both sides support it.
- **WPA3-Personal (SAE)** runs on the host through the firmware's external authentication events, with
  hash-to-element. The firmware asks for the full exchange on every reconnect, so there is no fast
  reconnect; a join takes about 280 ms. `netctl connect SSID PASS --akm sae` forces SAE.
- **Power save is on** (`brcmf.pm=2`, as in Linux). Wi-Fi and Bluetooth share one antenna; with power
  save off, a Bluetooth keyboard loses key presses.
- **Multicast.** Init sets the `allmulti` firmware variable, without which mDNS and IPv6 neighbour
  discovery do not arrive. The network stack filters by group.
- **Kexec and reboot.** The chip is powered down (`WL_REG_ON` low) on kexec, restart and power-off, and
  held low for 200 ms at probe. A failed firmware start is retried once.
- **Failures.** An access point that rejects the handshake is backed off for 10 minutes; a profile is
  marked wrong-key only after `wifi.wrongkey_bss` (default 2) different access points say so. 5 GHz is
  preferred (`wifi.prefer5=1`).
- **MAC address.** From the device tree or OTP when available; otherwise `brcmf.mac=` or the Ethernet
  address from the firmware's `smsc95xx.macaddr=` plus 1.

| Boot option | Default | Meaning |
|---|---|---|
| `brcmf.pm=auto\|0\|1\|2` | 2 | Power save; `auto` leaves the firmware's own setting |
| `brcmf.btc=<n>` | firmware's | Bluetooth coexistence mode |
| `brcmf.roam=auto\|off\|linux` | auto | Firmware roaming; `auto` sets nothing |
| `brcmf.country=XX` (or `wifi.country=`) | | Regulatory country |
| `brcmf.mac=` | | MAC address fallback |

**`brcmfctl`** talks to the driver through the control file `/etc/brcmf.ctl`: `status`, `scan`,
`join [ssid=..] [akm=auto|2|6] [mfpc=..] [mfpr=..] [pm=..] [roam=..]`, `rxstat` (the firmware's receive
counters into `fw_rx:`), `diag [lines=N]`, and `retry [knobs]`, which restarts the chip. A `join` that
ends the running link reports it, so autoconnect takes over. `/proc/net/nic` shows the `wifi0` state,
the join options, `group_rx:` (group frames, router advertisements, bus losses by cause) and
`rx_discarded:`.

Open: on one board about half of the IPv6 router advertisements do not arrive (the counters above are
there to find out why), and weak access points still produce handshake timeouts.

## DMA, GPIO and HDMI audio

- **dma40** (`drivers/src/bcm2712_dma40/`): the BCM2712 40-bit DMA engine, with memory copies and cyclic
  memory-to-FIFO rings, interrupt or polled completion and a boot self-test.
- **GPIO and pin control** (`bcm2712_gpio.rs`): the `gio` and `gio_aon` banks, pin tables for the C0 and
  D0 steppings generated from Linux by `scripts/gen-bcm2712-pinctrl.py`, and the chained interrupt
  controllers. The stepping comes from the chip id; an unknown stepping refuses pin mux. Boards ship
  with D0, and the card carries the D0 device tree.
- **HDMI audio** (`drivers/src/hdmi_audio/`): IEC958 subframes into the HDMI0 audio FIFO through a
  dma40 cyclic ring, registered as a PipeWire backend (see [audio.md](../audio.md)).
  - The DMA request line depends on the stepping: 10 (HDMI0) and 17 (HDMI1) on C0, 12 and 13 on D0.
    `hdmi.dreq=N` overrides it.
  - A read-only probe first decides HDMI or DVI and measures the pixel clock (`hdmi.probe=0` disables
    it). The clock regeneration values follow the display mode after a modeset.
  - A stream that does not move for 300 ms is restarted, at most five times; then it is declared dead
    and input is drained at the stream's own rate, so PipeWire never blocks. The next `SET_PARAMS`
    gives it another try.
  - `hdmi.audio=0` disables the driver.

## V3D GPU

`drivers/src/v3d/` is the kernel driver for the V3D 7.1 GPU: power and identification, the GPU MMU, the
interrupt lines, and the job queues for `SUBMIT_CL` (with binner overflow and hang reset), `SUBMIT_TFU`
and `SUBMIT_CSD`. It implements Linux's v3d UAPI, so stock Mesa `v3d` and `v3dv` run on it. The kernel
reaches it through a table of operations (`KV3dOps`), so it builds in or as a module (`V3D=y|m|n`, see
[kernel/modules.md](../kernel/modules.md)). On machines without the GPU a stub answers the same UAPI
([graphics/drm-kms.md](../graphics/drm-kms.md)).

What Mesa and test programs see of it (one address space per DRM open, buffer and queue limits, job
order, the 10 s fence timeout, hangs, stuck or lost interrupts) is in
[graphics/pi-kms.md](../graphics/pi-kms.md#v3d-kernel-rules). What belongs to the board:

- **Stuck interrupt line.** A line that is asserted with an empty status register is named in the log
  (`core=281 stuck`) and the driver polls from then on.
- **Power.** The firmware leaves the graphics power island on without the `POWOK` bit, so the driver
  accepts that state. `v3d.pwr=fw` asks the firmware instead, `v3d.pwr=nogate` skips the check,
  `v3d.pwr=rst` resets the whole block when its interrupt stays asserted (not yet tried on the board).
  To try on a healthy board: `v3d.pwr=rsttest` does that reset on every boot, and `v3d.irq=poll` requests no
  interrupt line and polls, as with a stuck one.
- **Kexec** stops the GPU and its bus traffic first.

| Option | Meaning |
|---|---|
| `v3d.probe=1` | Run and print the bring-up steps (`ver=71 rev=10 cores=1 qpus=12 ...`) |
| `v3d.arm=0` | Do not offer the device to userspace |
| `v3d.selftest=` | Kernel self-tests |
| `v3d.headless=WxH` | Headless scanout sink ([above](#v3d-scanout-and-the-hvs)) |
| `v3d.sweep=0` | The tick does not check the interrupt status register (the check keeps a lost interrupt from hanging the queue) |
| `v3d.pwr=fw\|nogate\|rst\|rsttest` | Power check, see above |
| `v3d.irq=poll` | Poll instead of requesting the interrupt lines |
| `v3d.ctxstat=1`, `v3d.csdcheck=0` | See [pi-kms.md](../graphics/pi-kms.md#kernel-command-line-options) |

**`/proc/leandros_v3d`** (root only) shows where GPU time goes: the V3D clock and throttle bits, then
counts and busy time per job kind, `gap_us` (GPU empty although a job was queued), `idle_us`,
`queue_wait_us`, time per process and the last 96 jobs. Read it twice and subtract.

**Tests.** `scripts/pi-gpu-smoke.sh` (kmscube, `es31test`, `vkprobe`; 5 of 5 with a monitor and no
compositor running, 4 of 5 without a monitor), `v3dmmutest` on the device, and host tests in
`drivers/v3d-tests` and `drivers/v3d-power-tests`. `scripts/pi-v3d-sysfs.sh` gives a root file system
that was built for QEMU the platform-device identity Mesa expects.

## KVM on the Pi

A LeandrOS built with `CONFIG_KVM=y` is a hypervisor on the board. Release images are not built that
way:

```sh
./scripts/build-all.sh --arch aarch64 --rpi5 --kconfig kvm
```

- **EL2.** The firmware enters the kernel at EL2. A kernel without KVM drops to EL1 and leaves a small
  EL2 stub (`[el] running at EL1 (EL2 stub)`), so a kexec can hand EL2 to the next kernel. A KVM kernel
  keeps EL2 in VHE mode (`[el] running at EL2 (VHE)`) and offers `/dev/kvm`. Kexec works between KVM
  and non-KVM kernels in every direction. The first KVM kernel must be reachable from the firmware
  through kernels that kept the stub.
- **vGIC.** The GIC-400 is a GICv2, so guests run with `gic-version=2`.
- **What runs.** `kvmtest all` passes; Alpine's QEMU with `-accel kvm -cpu host -M virt,gic-version=2`
  boots a Linux guest with four CPUs, virtio-blk and virtio-net, and a live migration with
  `dirty-ring-size=4096` completes.
- **Limits.** That QEMU has no virglrenderer, so tests that need a virgl GPU skip. `kvmtest` is staged
  by the test script (`kvmqemutest.py`), it is not in the Pi root.

KVM itself is described in [kernel/kvm.md](../kernel/kvm.md). A Pi that runs Linux as a KVM *host* for
LeandrOS guests is a different arrangement: [virtual-machines.md](virtual-machines.md#aarch64-kvm-on-a-pi-5).

## Board support: watchdog, panic, fan, identity

| Device | Driver and behaviour | Options |
|---|---|---|
| Watchdog (BCM2712 PM) | Armed first thing at boot with its 15 s maximum; fed only while every busy CPU ticks and every idle one answers. A CPU stuck with interrupts masked resets the board after about a minute. It also backs `/dev/watchdog` | `wdt.off=1`, `wdt.user=0` (no device node), `wdog.selftest=1\|2`, `wdog.klog=0` (do not save the kernel log before the reset) |
| Panic | The panic handler stops feeding the watchdog and resets the board after a delay | `panic.reset=<s>` or `panic=<s>` (default 5; 0 halts) |
| Stuck CPUs | With `stop.fiq=1` a stop request (panic, kexec) reaches CPUs that keep interrupts masked, through a FIQ | `stop.fiq=1` (off by default) |
| Fan (`rp1_fan`) | Follows the device tree's thermal trip points, full speed at 85 °C. `/proc/thermal` has a `fan:` line (state, level, RPM) | `fan=auto\|off\|0..4` |
| Undervoltage, throttling | The firmware's throttle word is polled; changes are logged and shown in the `power:` line of `/proc/thermal` | `power.uvolt=off` |
| Random numbers | `rng200`: boot seed and reseed source | |
| Clock | The firmware RTC is read at boot and written by `clock_settime` | |
| CPU clock | An on-demand style governor | |
| Bluetooth address | `auto` uses the Ethernet address plus 2 (Wi-Fi uses plus 1). Changing it invalidates pairings | `bt.bdaddr=auto\|dt\|otp\|keep\|xx:xx:..` |
| `/dev/mem` | Needs `CAP_SYS_RAWIO`; RAM is `EPERM`, device ranges are mapped uncached. There is no `/dev/kmem` | |

Code: `drivers/src/rpi_misc.rs`, `rpi_pm.rs`, `rp1_fan.rs`, `pi5_board.rs`; pure logic with host tests in
`rpi_misc_logic.rs` (`drivers/rpi-misc-tests`).

## Updating a running Pi over the network

With network and sshd up, no card swap is needed. Kernels live in the root at
`/boot/pi/{trial,good,prev}/{kernel,initrd,info}` and are entered with `kexec`. The firmware still
boots the card's `kernel.img`, which this flow never writes, so **a power cycle is the recovery**.

```sh
export LEANDROS_REMOTE=pi LEANDROS_PI_HOST=<pi-address>
./scripts/build-all.sh --arch aarch64 --rpi5
python3 scripts/remote.py pi-deploy        # upload to /boot/pi/trial, kexec, wait, check uname -v
python3 scripts/remote.py pi-status        # slots, running kernel
python3 scripts/remote.py pi-promote       # trial -> good (only while running the trial)
python3 scripts/remote.py pi-boot good     # after a power cycle
python3 scripts/remote.py pi-sync          # update the root file system from the current build
```

- `pi-deploy` refuses a kernel that is not linked at `0x200000`. The firmware's command line is kept;
  `--append` adds arguments for that boot only.
- `pi-sync` compares a manifest of the build's root (paths, modes, checksums) with the live root and
  uploads changed files in verified bundles with an atomic rename per file. `--dry-run`, `--list` and
  `--plan-out` preview it.
- A kexec on this board keeps the firmware's reserved memory, parks the secondary CPUs (the Pi's
  firmware never restarts a CPU after `CPU_OFF`), stops every bus master and tears down EL2 state.
- **Without network:** `scripts/pi-serial-push.py <local> <remote>` pushes a file over the serial
  console to the in-guest `serrx` (checksummed, atomic), and `scripts/pi-serial-kexec.sh` pushes a
  kernel and initrd and starts them.

### `scripts/device-update.sh`

`scripts/device-update.sh pi <expected-tag>` is build check, deploy, verify and promote in one command
and under one device lock. It refuses a build older than HEAD, runs `pi-deploy`, then checks that SSH
works, that the booted slot is `trial` with the current commit, that `uname -v` contains the tag and
that the kernel log has no panic, watchdog or oops line; it prints `/proc/leandros_sd`, and only then
promotes. A failed check exits 1 and leaves the previous `good`. It never changes what the firmware
boots and never prints a command line.

| Option | Meaning |
|---|---|
| `--trial-only` | Deploy and check, never promote (`TRIAL OK (not promoted)`) |
| `--append ARGS` | Extra command-line arguments for the trial boot only |
| `--sync-root` | After the checks, update the root file system from the same build (`pi-sync`), then promote |

Build the Pi kernel with `--rpi5`. The laptop form of the script is in
[laptop.md](laptop.md#updating-the-laptop-kernel).

## The `raspi4b` QEMU path

`./scripts/build-all.sh --arch aarch64 --raspi4b` and `./scripts/run-qemu.sh --raspi4b` boot the kernel
on QEMU's BCM2711 model, because QEMU has no Pi 5. It tests two things without a board: the SDHCI driver
against QEMU's SDHCI model (base `0xfe300000`), and the mailbox protocol. The `sdcardtest.py` test boots
this build from a card with a partition table and checks loop mounts, `fstrim` and the `discard` mount
option. Cache and DMA coherency cannot be tested this way.

## Limitations

- The monitor must be attached at power-on. `pi.kms=2` is opt-in; HDMI1, scaling and YUV planes have
  had little or no time on hardware. No tiled or compressed scanout, no HDR.
- HDMI audio has not been confirmed by ear.
- Video: only HEVC decodes in hardware, and 10-bit only with `hevc.main10`.
- Wi-Fi: no fast reconnect with WPA3; see the open points in the Wi-Fi section.
- KVM: no virgl GPU for guests.
- Storage: the SD card is the only disk. It has no home partition, so `/home` is on the root.
- The firmware's MAC address tag cannot be read on this board, hence the derived addresses.
- `scripts/deploy-rpi5.sh` is stale (see [above](#updating-the-kernel-on-a-prepared-card)).

## Code and tests

| Part | Files |
|---|---|
| Build and card scripts | `scripts/build-all.sh`, `scripts/prepare-rpi5-sdcard.sh`, `scripts/check-rpi5.sh`, `linkers/aarch64-direct.ld`, `configs/rpi5_defconfig` |
| Early boot | `arch/aarch64/src/uart.rs`, `gic.rs`, `smp.rs`, `hyp.rs`; `kernel/src/main.rs` |
| SD card | `drivers/src/sdhci.rs`, `sdhci_blk.rs`, `rpi_misc_logic.rs` (policy) |
| PCIe, RP1 | `drivers/src/brcmstb_pcie.rs`, `brcmstb_hw.rs`, `rp1.rs`, `rp1_clk.rs`, `rp1_gpio.rs`, `rp1_usb.rs`, `dwc3_hw.rs`, `macb.rs` |
| Wi-Fi | `drivers/src/brcmf/`, `userland/brcmfctl/` |
| Display and GPU | `drivers/src/rpi_mailbox.rs`, `v3d/`, `v3d_scanout.rs`, `hvs_plane.rs`, `pi_kms/`, `hdmi_audio/`, `bcm2712_dma40/` |
| Video | `drivers/src/rpi_hevc/`, `kernel/src/v4l2/` |
| Updates | `scripts/remote.py` (`pi-*`), `scripts/pi_card.py`, `scripts/pi_sync.py`, `scripts/device-update.sh`, `kernel/src/tryboot.rs`, `userland/espctl/src/picard.rs` |

Host tests live next to the drivers: `drivers/brcmf-tests`, `macb-tests`, `dwc3-tests`, `rp1-tests`,
`bcm2712-tests`, `brcmstb-tests`, `dma40-tests`, `hdmi-audio-tests`, `hdmi-probe-tests`, `hevc-tests`,
`pikms-tests`, `rpi-misc-tests`, `sdio-tests`, `v3d-tests`. `scripts/check-rpi5.sh` compiles the Pi
configuration and is required for every kernel change. In QEMU, the `raspi4b` boot covers SDHCI and the
mailbox, and the aarch64 `--direct` boot covers the entry stub.

## See also

- [README.md](README.md): all targets
- [drivers.md](drivers.md): the driver crates and the rules drivers follow
- [kernel/arch-aarch64.md](../kernel/arch-aarch64.md): exception vectors, GIC, timer, PSCI
- [graphics/pi-kms.md](../graphics/pi-kms.md), [graphics/mesa.md](../graphics/mesa.md)
- [servers/bluetooth.md](../servers/bluetooth.md)
- [servers/f2fs.md](../servers/f2fs.md) and [servers/block-devices.md](../servers/block-devices.md): F2FS and the block layer
