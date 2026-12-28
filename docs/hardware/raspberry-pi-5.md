# Raspberry Pi 5

LeandrOS boots on a real Raspberry Pi 5 (BCM2712, Cortex-A76) from its SD card: firmware → kernel →
init → F2FS root on the card → `pivot_root` → getty → `login:` → an interactive `brush` shell, all
over the board's debug UART, and since late October 2026 also over the network (Ethernet, Wi-Fi, USB),
with Bluetooth, HDMI audio, a V3D-rendered GL stack, the COSMIC desktop on a real monitor (since 2026-11-25), a hardware HEVC decoder and, built with `CONFIG_KVM`, KVM at EL2. This page covers the `rpi5` build, preparing and
updating a card, the bring-up bugs that only real silicon exposed, the RP1 / Wi-Fi / GPU / board drivers,
and the network kernel-update flow. Bluetooth has its own page: [servers/bluetooth.md](../servers/bluetooth.md).

## Status

| Area | State |
|---|---|
| Boot to a shell prompt over serial | **Working** since 2026-08-20 (`bc9de03`..`b328db7`) |
| SD card (SDHCI) read/write, F2FS root | **Working**; UHS-I SDR104, ADMA2 multi-block and a sleeping interrupt wait are the defaults (see [SDHCI](#sdhci)) |
| PCIe (`pcie2`) and RP1 | **On by default** since 2026-10-28; `pcie.rpi5=0` opts out |
| Ethernet (RP1 Cadence GEM + BCM54213PE, `eth0`) | **Working** (1000M up in the 2026-10-28 matrix); bulk send fixed by CUBIC, see [Ethernet](#ethernet-gem--macb) |
| USB (RP1 DWC3, two xHCI roots) | Probed and enumerated on hardware (`lsusb` shows two 1d6b:0003 root hubs) |
| Wi-Fi (CYW43455 over SDIO, `wifi0`) | **Working**: firmware download, WPA2 and WPA3-SAE (H2E) joins with a host 4-way handshake, DHCP; survives kexec |
| Bluetooth | `/dev/hci0` over uarta, `btd`/`bthid` supervised by init; see [servers/bluetooth.md](../servers/bluetooth.md) |
| Network kernel updates | **Working**: `remote.py pi-deploy` / `pi-boot` / `pi-promote` / `pi-sync`, wrapped by `scripts/device-update.sh`; serial push as the no-network fallback |
| Card kernel (tryboot A/B) | **Working** on a real card: `remote.py pi-card`, firmware `tryboot`, a kernel-side trial deadline, `/proc/tryboot`; see [Card kernel slots](#card-kernel-slots-and-dual-boot) |
| SD write safety | A card that is not LeandrOS's own is never written; see [SD write lock](#sd-write-lock) |
| V3D 7.1 GPU | Ladder green on hardware (`v3d.probe=1`); Mesa `v3d` renders GLES and `v3dv` Vulkan; one GPU MMU page table per DRM open; `V3D` is `y`/`m`/`n`; `scripts/pi-gpu-smoke.sh` 4/5 with a headless sink (the fifth needs a monitor) |
| Display scanout | **Working on a real monitor** (2026-11-25): firmware-framebuffer copy and HVS zero-copy flip at 59-60 fps; with `pi.kms=2` a real KMS driver: EDID modes, modesets, hotplug, planes, and HDMI1 as a second output; see [V3D scanout and the HVS](#v3d-scanout-and-the-hvs) and [Pi KMS](#pi-kms-pikms) |
| COSMIC desktop | **Renders on v3d** on a real monitor (2026-11-25), also at 2560x1440 and 3840x2160@30 with `pi.kms=2`; the frosted glass is off by default because it halves the frame rate, see [What a COSMIC frame costs](../graphics/pi-kms.md#what-a-cosmic-frame-costs); the monitor must be attached before power-on |
| HDMI audio | Implemented (IEC958, MAI, dma40 ring) as a PipeWire backend; on D0 the `sndtest` stream plays with no restarts or stalls; audible output not confirmed (the test monitor has no speakers) |
| HEVC decode | **Working**: `rpi-hevc-dec` as `/dev/video19` (stateless) and `/dev/video20` (stateful) behind `CONFIG_RPI_HEVC=y`; see [HEVC decoder](#hevc-decoder) |
| KVM | **Working on the real Pi** with a `CONFIG_KVM=y` kernel: EL2 (VHE), GICv2 vGIC, dirty logging and live migration; see [KVM on the Pi](#kvm-on-the-pi) |
| Watchdog, panic reset, fan, RNG, RTC, thermal | Implemented; fan curve and wedge/panic behaviour confirmed on the Pi where noted below |
| HDMI console via the VideoCore mailbox | Implemented and proven on QEMU `raspi4b` (`f480fbe`) |
| SMP | Four cores via PSCI; kexec keeps all four (secondaries are parked, not powered off) |

## Building

Build with the `rpi5` feature to select the correct UART, GIC, and MMU addresses for the BCM2712 SoC,
and to link the direct-boot kernel at the address the Pi firmware loads it to:

```sh
./scripts/build-all.sh --arch aarch64 --rpi5
```

`build-all.sh` derives the Pi's linker script from `linkers/aarch64-direct.ld` with a single `sed`
that changes `KERNEL_PHYS` from QEMU virt's `0x40080000` to **`0x00200000`** (written to
`target/aarch64-direct-rpi5.ld`), so the two cannot drift apart. It then produces the flat image
`target/final-aarch64/kernel-direct.bin` with `objcopy -O binary`.

> An older revision of the README said the Pi 5 kernel links at `0x80000`. That was the generic
> AArch64 default and is not what the tree does: the firmware's own `kernel_2712.img` loads at
> `0x200000`, and `0x40080000` is refused outright (see bug 2 below). The comments in
> `scripts/deploy-rpi5.sh` still mention `0x80000` and are stale.

`build-all.sh` looks for `llvm-objcopy` **and** `rust-objcopy` (in the toolchain sysroot and on
`PATH`). It used to probe only `llvm-objcopy`; on a toolchain that ships `rust-objcopy` the flat image
silently stopped being regenerated and was **2.5 weeks stale** before anyone noticed (`c1d4162`),
because the SD-card scripts only test that the file *exists*. A missing objcopy now prints a loud
warning instead.

**Image provenance pitfall.** `--rpi5` (and `--raspi4b`) overwrite the shared
`leandros-limine-aarch64.img` with a board-feature kernel. Booting that image on QEMU `virt` faults
in early console setup — on the BCM UART address — *before printing anything at all*. When a
QEMU aarch64 boot is silent, check which feature set the image was built with before debugging
code; rebuild without `--rpi5` to get a genuine virt kernel.

## Preparing an SD card

`scripts/prepare-rpi5-sdcard.sh` wipes a card, creates an MBR with a **512 MiB FAT32 boot
partition** (`RPI5BOOT`) plus a **type-0x83 F2FS root partition** filling the rest, writes the
populated F2FS root built by `scripts/mkfs-f2fs-populated.py` (the same userland as the QEMU disks),
and populates the boot partition for one of two boot paths. Linux and macOS hosts are both
supported.

```sh
# RPi firmware loads the flat kernel image directly, no bootloader in between
sudo ./scripts/prepare-rpi5-sdcard.sh --boot-mode direct /dev/mmcblk0   # or /dev/diskN on macOS

# RPi firmware loads the vendored RPI_EFI.fd, which boots Limine, which loads kernel.elf + initrd
sudo ./scripts/prepare-rpi5-sdcard.sh --boot-mode limine /dev/mmcblk0
```

It downloads and caches the Broadcom GPU firmware blobs (`start4.elf`, `fixup4.dat`) from the
[RPi firmware repo](https://github.com/raspberrypi/firmware/tree/master/boot) on first run; pass
`--firmware-dir <dir>` to supply them from a local copy instead. The Limine path uses the same
Limine release as `build-all.sh` (11.4.1, protocol revision ≥ 6).

macOS has no "Linux" partition type in `diskutil`, so partition 2 is created as a placeholder and its
MBR type byte is patched to `0x83` afterwards. The kernel's SDHCI driver finds the root by parsing the
MBR for the first `0x83` entry (`find_f2fs_partition` in `drivers/src/sdhci.rs`); the USB-stick
writer uses the same scheme, so both media are found the same way.

**Device safety.** The script rejects nonexistent disks, partitions and the root disk, and asks you
to type the device name — unless `-y` is passed, which skips that confirmation. Device numbers move:
the same card has enumerated as different `/dev/diskN` nodes on the same Mac across sessions. Always
re-derive the node (`diskutil list external`, or `diskutil info` showing Protocol USB, Location
External, Removable Yes) immediately before each run, and never reuse a device path from shell
history. A dependable external USB SD reader is the recommended way to write cards from a laptop.

### What the direct-boot `config.txt` says, and why

| Setting | Why |
|---|---|
| `kernel=kernel.img`, `arm_64bit=1` | The firmware does not parse ELF for `kernel=`: it copies the file verbatim and branches to its first byte, so the card carries the flat image. |
| `kernel_address=0x200000` | The VideoCore does the loading and reaches only low memory. `0x40080000` is refused *before the file is read*. |
| `initramfs initrd.cpio 0x10000000` | Same low-memory rule; must match `INITRD_PHYS` in `kernel/src/main.rs` (QEMU uses `0x48000000`). Above the kernel image, below the firmware's own framebuffer at `0x3f800000`. |
| `enable_uart=1` | Serial console on the debug connector. |
| `uart_2ndstage=1` | Makes the bootloader narrate every load — the diagnostic for refused loads. |
| `framebuffer_*`, `hdmi_force_hotplug=1` | Harmless leftovers: they do **not** make the Pi 5 firmware publish a framebuffer node (see [Display](#display-the-videocore-mailbox-framebuffer)). |

## Updating the kernel on a prepared card

Only the kernel on the FAT partition needs rewriting between iterations; the F2FS root is untouched.
For a card prepared with `--boot-mode direct`, copy the fresh flat image over `kernel.img`:

```sh
./scripts/build-all.sh --arch aarch64 --rpi5
cp target/final-aarch64/kernel-direct.bin /Volumes/RPI5BOOT/kernel.img   # macOS mount point
```

No root privileges are needed on macOS for this. Keeping the stock `kernel_2712.img` on the card as a
known-good fallback is worthwhile (see [lessons](#lessons-from-the-bring-up)).

`scripts/deploy-rpi5.sh` is the older update path the README documented:

```sh
sudo ./scripts/deploy-rpi5.sh \
    target/final-aarch64/kernel-direct \
    /dev/mmcblk0
```

It mounts partition 1, copies the given file as `kernel.elf`, and rewrites `config.txt` to
`kernel=kernel.elf`. That predates the bring-up finding that the Pi 5 firmware takes a flat image,
not an ELF, so on a card prepared in direct mode it replaces a working configuration with one that
points at an ELF. Until it is updated, prefer the copy above.

## The serial console

The console is the **dedicated 3-pin JST debug connector** (BCM2712 `uart10` at physical
`0x10_7D001000`), 115200 8N1, driven by `arch/aarch64/src/uart.rs`. It is **not** the GPIO 14/15 UART:
that one lives inside RP1, behind PCIe, and is not used as the console (RP1 is brought up later in
boot, and a console must work before that). Any 3.3 V USB-serial adapter works; on Linux the reading user typically needs to
be in the `uucp`/`dialout` group.

On `rpi5`, `uart::reinit` **inherits** the firmware's programmed divisors (`IBRD`/`FBRD`/`LCRH`)
instead of computing them. The measured values were `IBRD=24, FBRD=0`, i.e. a UART clock of about
44.2 MHz — neither the DTB's `clk_uart = 9.216 MHz` (which would give `IBRD=5`) nor QEMU's 48 MHz
(`IBRD=26`). Do not "fix" this back to a constant.

## How the Pi boots

1. Boot ROM → `start4.elf` → `config.txt`; the firmware loads `kernel.img` at `0x200000`, the initrd
   at `0x10000000`, and passes the BCM2712 device tree.
2. The direct-boot entry stub (`_start`, placed at image offset 0 by `KEEP(*(.text.boot))`) drops
   EL2 → EL1, builds early page tables, enables the MMU **and the caches**, and enters `kernel_main`.
3. `kernel_main` installs the exception vectors before its first MMIO touch, so an unbacked address
   produces an `ESR`/`FAR` line naming it rather than minutes of silence.
4. The GIC-400 is driven as GICv2, the mailbox framebuffer is requested, and the SDHCI driver brings
   up the card. The BCM2712 `pcie2` root complex and RP1 are brought up by the board code (no ECAM:
   `BOOT_INFO.pci_ecam_base = 0`), unless `pcie.rpi5=0` (see [PCIe and RP1](#pcie-and-rp1)).
5. Init mounts F2FS from partition 2, `pivot_root`s, and starts the serial getty.

Pi builds stay GICv2-only by `cfg` (GIC-400); the GICv3 detection used on QEMU virt is compiled out.
See [kernel/boot.md](../kernel/boot.md) and [kernel/arch-aarch64.md](../kernel/arch-aarch64.md) for the
generic parts of this sequence.

## Bring-up: six bugs QEMU could not show

On 2026-08-20 the direct-boot path met real silicon for the first time. Every one of these bugs was
invisible in QEMU **by construction**, not by luck — each is a place where the emulator models
something away (`390eccd`):

| # | Bug | Why QEMU hid it | Fix |
|---|---|---|---|
| 1 | `_start` was not at image offset 0. The linker kept `*(.boot)` but the stub's section is `.text.boot`, so it fell into `*(.text*)` 0xbf8 bytes in, with the exception vectors at offset 0. | `-kernel` loads the **ELF** and jumps to `e_entry`; the Pi loads a **flat** binary and jumps to byte 0. | `KEEP(*(.text.boot))` first. |
| 2 | `kernel_address=0x40080000` is unloadable. | That address is QEMU virt's RAM base. | Link and load at `0x200000`; initrd at `0x10000000`; both below 1 GiB. |
| 3 | Early page tables covered only 0–4 GiB, with 0–1 GiB as Device memory. The test board has 16 GiB. | QEMU virt's memory map, not the board's. | PUD entries 4..15 (Normal), 64/65 (Device, for `uart10`, GIC-400 and SDHCI); 0–1 GiB Normal on `rpi5`. |
| 4 | UART divisor computed from the wrong clock. | Peripheral clocks are whatever the model says. | Inherit the firmware's divisors. |
| 5 | **Caches were never enabled** — the stub set `SCTLR_EL1.M` but not `C`/`I`. AArch64's exclusive monitor needs cacheable memory, so `LDXR`/`STXR` never succeeds and the **first `spin::Mutex::lock()` spins forever** (it was in `mm::buddy::reserve_range`). | TCG implements exclusives regardless of cacheability. | Enable `C` and `I`. This path could never have worked on any real ARM core. |
| 6 | **Non-cacheable page-table walker.** With caches on, `TCR_EL1 = 0x280100010` still declared table walks Non-cacheable and non-shareable, so the CPU wrote PTEs into L1 through a write-back mapping while the walker read around the cache and saw stale zeros. Every mapping made *after* the cache enable was invisible: the kernel ran, userspace never started — an infinite silent fault loop with `far == elr ==` init's entry and DFSC 0x04. | TCG has no caches. | `TCR_EL1 = 0x2B5103510` (write-back write-allocate walks, inner-shareable). |

Bug 6 is half of bug 5: enabling the data cache without telling the table walker about it is worse
than leaving both off, because the earlier tables still work and the failure moves somewhere
unrelated. The console survived only because the PUD-65 *block* mapping happened to cover the PL011.

Two further fixes landed with the bring-up:

- **PCIe must be off on `rpi5`.** BCM2712 publishes a `pcie@120000` node, so the DTB yields an ECAM
  base, but the controller needs link training this kernel does not do. Scanning it reads unbacked
  Device memory (runs of `0xDEAD`/`0xD0D0` vendor IDs) and raises **asynchronous** external aborts.
  Those sit pending behind `DAIF.A` until the scheduler unmasks for userspace, then all land at once
  as `[EXC] ESR=0xBE000011` (SError) with `ELR` at the userspace entry point — **implicating init,
  which is innocent**. The cost is the RP1 devices (USB, Ethernet), which had no drivers then; today the board code trains the link ([PCIe and RP1](#pcie-and-rp1)).
- **`--rpi5` did not compile**: `sdhci` lacked the `read_blocks`/`flush` that `servers/f2fs` reaches
  through the `drivers::blkdev` alias.

## SDHCI

`drivers/src/sdhci.rs` is a polled PIO driver for the SD Host Controller (SDHCI Simplified
Specification 3.0). On `rpi5` it drives `mmc@fff000` (`brcm,bcm2712-sdhci`, physical
`0x10_00fff000`) — not `mmc@1100000` (the on-board SDIO Wi-Fi) or the disabled legacy `mmc@1108000`.
Its public API mirrors `virtio_blk` (`init`, `read_block(s)`, `write_block`, `flush`, `has_f2fs`,
4096-byte blocks), so `drivers::blkdev` selects between the two at compile time and nothing else in
the kernel changes. On Pi builds `drivers/src/blkdev_sdhci.rs` re-exports it with the registry's naming
helpers (`vdX` names, root = index 1); runtime registration of other disks returns `Unsupported`.

### Bugs found on real hardware (`bbf2a63`)

- **The `ACMD41` argument was `0x5100_0000`.** Its comment claimed "HCS | 3.3 V window" but it set bit
  24 (S18R) and an **empty voltage window**. Per the SD spec, an ACMD41 with no VDD window is an
  *inquiry*: the card reports its OCR and stays idle, the busy bit never clears, and the poll loop
  cannot terminate. It is now `0x40FF_8000` (HCS + 2.7–3.6 V). The correct window came from the
  firmware itself, which prints the card's OCR (`c0ff8000`) during its own probe.
- **Interrupt status was never cleared before issuing a command.** The wait helper cleared only the
  bits it waited for, so a stale Transfer Complete satisfied the *next* transfer's wait instantly;
  host and card desynchronised and every later command timed out. `send_command` now clears the
  normal and error status registers first.
- **No error recovery.** SDHCI 3.0 §3.10 requires a CMD+DAT line reset after an error; without it the
  inhibit bits stay asserted and one bad sector poisons every access afterwards. A failure now issues
  `SWRST_CMD | SWRST_DAT`.
- **Unbounded waits.** Every wait was a bare `loop`. All are bounded (`SPIN_LIMIT`) with stage markers;
  a lowercase marker on the console means that stage timed out.
- Diagnostics latch `(NORMAL << 16) | ERROR` *before* clearing — the first version read them after
  they had already been cleared and always printed zero.

### Bus speed negotiation (`1efd015`)

Identification runs at the slowest clock (about 390 kHz on the Pi), at which `brush` takes around two
minutes to demand-page in. After `CMD7`/`CMD16`, `negotiate_bus` climbs a **verified ladder** (on the Pi 5 the UHS-I attempt below runs first and this ladder is its 3.3 V high-speed fallback): `CMD9`
(CSD `TRAN_SPEED`), `ACMD51` (SCR), `ACMD6` to 4-bit, clock rungs, then `CMD6 SWITCH_FUNC` for high
speed, validated on the **64-byte DAT payload** (`status[16] & 0x0F == 1`), not on R1.

- **Every rung re-reads sector 0 and compares it** with a reference taken at the slow known-good
  setting. A misreported base clock makes the host run at twice what it thinks, and the controller
  reports nothing — only a data comparison catches it.
- Negotiation only ever **reads**, so a rung the bus cannot hold cannot corrupt the card.
- The divider is 10 bits split across register `0x2C` bits [15:8] and [7:6] (divisor `2N`), written
  as a **whole word**, never read-modify-write.

QEMU `raspi4b` result: `width=4 clk=26000kHz hs=1 base=52000kHz tran=25000kHz specver=2`; all four
degradation paths still boot, including total refusal falling back to the 101 kHz identification
floor. Expected effect on the Pi: roughly two minutes → about one second for that `brush` load.
Multi-block, ADMA2 and the UHS-I rungs on top of this ladder are covered below.

### Multi-block, ADMA2, UHS-I and the interrupt wait

Since the October-December 2026 lanes (`pisdperf`, `sduhs`, `sdadma`, `sdsleep2`) the card runs at the speed Linux gets on the same board.
Every item below is on by default and has a knob to turn it off:

- **Multi-block I/O** (`sdhci.multi=0` opts out). Contiguous spans go out as one `CMD18`/`CMD25` with Auto-CMD23 (see CMD23 below); any multi-block
  failure resets CMD/DAT, aborts with a manual `CMD12` and redoes the span sector by sector, and three such fallbacks disable
  multi-block for the rest of the boot. `sdhci.multitest=1` runs a single-vs-multi read comparison at probe. The boot line says which
  mode is active (`[sdhci] I/O mode: ...`). Multi-block was opt-in for a while (2026-10, after SSH was refused on a PCIe-enabled build, a cause never confirmed on the Pi); the later
  speed lanes made it the default.
- **ADMA2** (`sdhci.dma=0` opts out). 32-bit descriptors through one bounce buffer allocated below 4 GiB (the BCM2712 SD host sits behind an
  identity `dma-ranges`, so descriptors carry physical addresses); a span is up to 1024 sectors = 512 KiB per command, because at SDR104 the
  per-command overhead (CMD18/25, the auto command, card busy) is what caps 64 KiB spans. The engine is treated as non-coherent (`mm::dma_cache` clean and
  invalidate around each transfer). A probe-time read-only proof (the first 16 sectors through ADMA2 must match PIO) gates it, and any ADMA error resets
  the circuits and redoes the span through PIO; three failures turn ADMA off for the boot.
  Whether a request failed is told by the interrupt status. The ADMA Error Status register counts only for what is new in it: it can keep the
  value of an old error over the CMD/DAT reset, and requests that went well were then taken for failed ones until ADMA was off. `dma=`, `dma_fails=`
  and `adma_left=` (that register after the last abort) in `/proc/leandros_sd` tell the state.
- **Checking the data** (`sdhci.verify=1`, off by default, halves the speed or worse). Every multi-block read and write is read again and compared;
  if that differs, a read without DMA decides. A wrong read is put right, a wrong write is done again, and the log names the first sector, the
  sectors that differ and by how far they are shifted. `verify_spans` and `verify_bad` in `/proc/leandros_sd` count. `sdhci.verify=inject` also
  shifts one read on purpose, to show that the check works. It is there because of 2 wrong reads in 2712 on a Pi 5 (4 KiB with the data
  that belongs 2 KiB further on, no error reported); see the next point.
- **CMD23** (on by default, `sdhci.cmd23=0` opts out; off on the Pi 4, where `sdhci.cmd23=1` turns it on). A multi-block request is announced with its
  number of blocks (Auto CMD23), as Linux does, instead of being open-ended and stopped by an Auto CMD12. It needs a card with CMD23 (SCR bit 33, SD 3.00) and a
  controller of version 3.00; two cards that Linux lists as hanging with CMD23 (ATP `AF SD`, Apacer `APUSD`) stay on CMD12. `cmd23=` in
  `/proc/leandros_sd` says what is in use and why: `on`, `no-card` (the card does not have it), `scr-error` (the card's SCR could not be read, 3 tries), `quirk`, `host`
  or `off`. Errors at run time never change from CMD23 to CMD12: a failed request is done again without DMA, then sector by sector, and logged each time.
  The reason: seen with one card on one Pi 5 (a SanDisk SR128 at SDR104), open-ended reads came back wrong now and then without any error. Only requests that
  start at one of every four 4 KiB blocks were hit (on the F2FS root the last one before a 16 KiB border), up to 7 minutes after the data was written;
  sectors 4 to 11 of the request then held the data 4 sectors further on. Linux on the same Pi got the same wrong data with open-ended reads (CMD18 and CMD12 by
  ioctl), and none with CMD23. That points to the card, but other cards and the combination with this controller and speed were not tried.
  **What to do:** if the log warns that CMD23 is not used, start with `sdhci.verify=1`, or use another card. A card that was used with a LeandrOS that read
  open-ended (before this default, or with `sdhci.cmd23=0`) may hold files that were copied from a wrong read: compare them with checksums or a backup. A
  file system check does not help, as it does not look at the contents of files.
- **Trying the recovery** (`sdhci.fail=inject`, for tests only). The first multi-block read and the first multi-block write of 8 KiB or more after the probe stop halfway,
  with the card waiting for the rest; `sdhci.fail=inject2` cuts the retry without DMA too, so that the request ends in single sectors. The log shows the cut, whether the
  card answered the `CMD12` of the abort, and its state after it (4 is right, 7 for a moment after a write). `flushes=` and `flush_fails=` in `/proc/leandros_sd` count the
  flushes and those that failed; the first eight failures are logged.
- **UHS-I SDR104** (`sdhci.uhs=0` opts out; it mirrors Linux's sdhci-brcmstb plus the mmc core): power-cycle the card at 3.3 V, `ACMD41` with S18R,
  `CMD11` voltage switch with the Pi 5 `vqmmc` GPIO (the SD I/O regulator on `gio_aon` 3, 5 ms settle), `CMD6` SDR104 (or SDR50), `CMD19` tuning,
  then a verify read. Any failure after `CMD11` power-cycles the card again through `SD_PWR_ON` and re-probes at 3.3 V high speed, exactly the
  software power cycle Linux does. With 512 KiB spans the raw scratch region measured 72 MB/s write and 89 MB/s read against Linux's 74 and 94.
- **A sleeping interrupt wait** (`sdhci.irq=0` opts out; `sdhci.sleep=0` keeps the masked `wfi` park instead of sleeping; `sdhci.route=0` keeps SPI 273
  on the boot CPU; `sdhci.spin_us=N` is the poll window before sleeping, default 50). Command Complete and Transfer Complete spin briefly and then the
  holder sleeps on a `KSemaphore` that the SPI handler raises (no spin window for ADMA spans of 32 KiB or more). Any registration failure, an IRQ-less
  completion run or a timeout falls back to polling for good; panic, reboot and kexec flushes never sleep. The first interrupt version only parked
  in `wfi` and measured slower than polling on the Pi (53/66 against 65/87 MB/s); sleeping the task is what made it a win (`dd` busy time about 30 % to 6 %).
  With `sdhci` built as a module (`=m`) the same wait is armed through the `kapi_irq_request_spi_any` export.
- **The tick stall** (`pitickstall`): the PIO loops open interrupt windows per sector and every 1024 spins of the polled waits, and take the
  `DEVICES` lock per block on reads. Since `sdhost` the controller itself is serialised by a `HOST` `IoMutex` with sleeping waiters (a lock that cannot be taken
  within 20 s gives `EIO`), while `DEVICES` is a copy-out descriptor table; kexec and reboot flushes wait bounded and panic paths use try-locks.

**Statistics.** `/proc/leandros_sd` carries, besides the write-policy state ([below](#sd-write-lock)), the interrupt counters (`irq=on|off|dead`, `irq_waits`,
`irqs`, `irq_timeouts`, `irq_misses`), the sleep statistics (`sleeps`, sleep time, spin hits, wake latency average and maximum, atomic polls) and per-phase times
inside ADMA spans (bounce copy and cache operations, descriptor setup, command send, wait). `/proc/diskstats` counts reads and writes per device in the Linux
17-field layout (`drivers/src/iostats.rs`, shared with the generic block layer; a whole-disk row includes its partitions): a 64 MiB `dd` moves `mmcblk0` by
131072 sectors. `btm` in `cosmic-term` reads it.

## SD write lock

The SD driver writes only to a card that is LeandrOS's own. At probe it evaluates a pure grant policy
(`rpi_misc_logic::sdgrant`, host-tested): the card must carry an F2FS root whose volume label is `leandros-root`,
the probe is fail-closed (a command line it cannot read, or a failed read, never grants), and the answer is
one gate that every write passes ([sdhci.rs](../../drivers/src/sdhci.rs)). Before 2026-11-26 the rpi5 build
exposed a foreign card's partitions read-write and fell back to the first `0x83` partition (found with a
Raspberry Pi OS card). Now:

- A **locked** card exposes no foreign partitions (`sdhci.expose=ro` registers them read-only for inspection);
  the grant is dropped when the card is replaced (card-detect is sampled at grant time).
- The **boot FAT** and the whole-card node (`/dev/mmcblk0` plus MBR partition nodes, lane sdraw; `BLKRRPART`
  re-reads the table; raw writes over the mounted root filesystem are `EBUSY`) are read-only unless a live
  `BLKWRWIN` window covers the write. This is how `espctl pi` changes a card without ever mounting
  the FAT through a filesystem driver.
- The whole-card node also accepts a `BLKWRWIN` window on the **own** (granted) card, and only then: `set_rw` is true only for it, the read-only check is skipped for
  mmc disks, and `BLKROGET` and sysfs `ro` report writable while a window is live, so `e2fsprogs` tools (which refuse a read-only node) work through the `blkwin`
  multi-call of `espctl`. A foreign card never opens a window.
- `sdhci.trust=` is the explicit override for a card without the label (logged when used).
- `/proc/leandros_sd` reports `state=` (`granted`, `locked`, `locked-ro-exposed`, `unprobed`), the reason, whether
  the card is `own` or `foreign`, the grant range and `writes_issued` / `writes_refused`. `scripts/device-update.sh`
  prints it after a Pi trial boot.
- The module build (`sdhci` as `=m`) follows the same power and 1.8 V pin policy as the built-in driver: no
  1.8 V request on an unpowered card (lane sdpins).

## Card kernel slots and dual boot

`kexec` updates ([below](#updating-a-running-pi-over-the-network)) never change what the firmware boots by
itself, so a power cycle always returns to the card's own `kernel.img`. To change that kernel safely there is a
second flow built on the firmware's **tryboot** feature:

- **Card side** (`userland/espctl/src/picard.rs`, `espctl pi ...`). The card's boot FAT is not mounted; every
  write is an explicit raw sector write on an allowlist, ordered so that a power cut at any sector boundary
  leaves a bootable card. Verbs: `setup` (one time: allocates free FAT sectors and adds `slots/`,
  `tryboot.txt`, `cmdline_try.txt`; never touches `config.txt` or `kernel.img`), `stage` (writes kernel and
  initrd into `slots/sN/`, verifies from the medium, sets the slot digit in `tryboot.txt`), `try`, `commit`
  (copies the one differing 512-byte sector of `tryboot.txt` into `config.txt`, so `os_prefix=slots/sN/`
  becomes the default), `abort`, `rollback`.
- **Host side** (`remote.py pi-card VERB [--dry-run]`, [scripts/pi_card.py](../../scripts/pi_card.py)). The gate:
  nothing reaches the card unless the build is a self-contained rpi5 direct-boot kernel that the Pi has already
  run through `pi-deploy`. It never prints the command line (which carries credentials).
- **Kernel side** ([kernel/src/tryboot.rs](../../kernel/src/tryboot.rs)). `reboot(RESTART2, "tryboot")` sets the
  firmware's `SET_REBOOT_FLAGS`, reads it back and notifies the firmware; the next reset reads `tryboot.txt`,
  whose `cmdline_try.txt` carries `leandros.tryboot=1`. A trial boot then runs a `tryboot` kthread that
  reboots plainly after `tryboot.deadline=<seconds>` (default 900) unless the trial is confirmed
  (`reboot tryboot-commit`). A plain reboot consumes no tryboot flag, so the firmware reads `config.txt` and
  boots the good slot. A commit in progress holds the deadline (a 300 s lease). The command line is never
  printed.
- **`reboot [N] [tryboot]`** follows raspberrypi/linux: a leading number is a one-shot boot partition (values
  of 63 and above ignored), and a `tryboot` without a number targets partition 1, where LeandrOS's
  `tryboot.txt` lives. On a dual-boot card (`autoboot.txt` pointing at another partition) this lets Linux run
  `reboot 1` to enter LeandrOS and LeandrOS run `reboot 3` to enter Linux; the SD root is chosen as the
  partition with the F2FS magic, not the first `0x83`. Verified on the real Pi 2026-11-21.
- **What the firmware did** is one line at boot, `[pifw] firmware boot: partition=N tryboot=0|1 pm_rsts=0x..`, read from the
  `/chosen/bootloader` node the bootloader adds to the device tree (Linux shows it as `/proc/device-tree/chosen/bootloader/`). A kernel
  started by kexec has no such node and no line. `partition` is the choice after `autoboot.txt`, `pm_rsts` the register before any kernel
  changed it.
- **The deadline belongs to the LeandrOS kernel, not to the flag.** The trial is one firmware flag plus the persistent `tryboot.txt`; the 900 s deadline is a LeandrOS
  kthread and never runs while Linux is up. An armed, uncommitted trial whose deadline passes while the Pi sits in Raspberry Pi OS needs no special handling: the
  next `reboot 1` from Pi OS boots the card's good slot (verified on the real Pi 2026-12-05). `/proc/tryboot` shows `state=off|armed|held|confirmed` with `deadline_s`, `left_s` and `holds`.
- **A kexec-started kernel never arms the deadline.** After `pi-deploy` (kexec) the new kernel inherits `leandros.tryboot=1` in its command line but is not a firmware
  trial; it ignores the marker, so no reset into the other boot partition fires 15 minutes later. `remote.py` also drops `leandros.tryboot=` and
  `tryboot.deadline=` when it reuses a command line (suite `kexectryboot`, both arches). A trial kernel clears the firmware's tryboot flag before a kexec, as
  before a plain reset.
### Other boot media

- `RPI5_USBROOT=1 ./scripts/build-all.sh --arch aarch64 --rpi5` builds the **USB-root profile** (`rpi5_usbroot`
  defconfig, kernel tag suffix `-usbroot`): no SD driver; the root is found by `PARTUUID` on a USB stick.
  [scripts/write-usb-rpi5.py](../../scripts/write-usb-rpi5.py) writes the stick (root F2FS, a home volume, a raw log
  partition, no ESP; it refuses anything that is not a whole, unmounted USB disk of the confirmed size).
- [scripts/stage-batocera-rpi5.sh](../../scripts/stage-batocera-rpi5.sh) stages a `leandros/` folder and a
  `tryboot.txt` on a Batocera Pi 5 boot partition (dry run unless `--apply`), checksumming every other file before
  and after; `--rollback` removes exactly the two things it created. That makes a second Pi that normally runs
  Batocera bootable into LeandrOS for a trial without touching its own system. The repository holds the staging
  tools and their tests only; nothing in it drives that Pi as a test farm.

## Display: the VideoCore mailbox framebuffer

**The Pi 5 firmware publishes no `simple-framebuffer` node, and `config.txt` cannot make it.** Its
DTB has a node named `fb` with `compatible = "brcm,bcm2708-fb"` and only a firmware phandle — no
`reg`, width, height or stride. Linux's driver gets the surface from the VideoCore mailbox, so it is
deliberately absent from the device tree. `framebuffer_width/height/depth` plus `hdmi_force_hotplug`
were tested and still gave `Physical base: 0x0, Resolution: 0x0`. (Dumping every FDT node name from
`kernel_main` — 242 on the board — settled this after two boots spent guessing node names.)

So the framebuffer has to be asked for (`f480fbe`). `drivers/src/rpi_mailbox.rs` implements the
VideoCore property interface:

- **Mailbox address from the board's own DTB**: `soc/ranges` applied to `mailbox@7c013880` gives
  `MBOX_BASE_PHYS = 0x10_7C01_3880` (inside the PUD-65 Device block), channel 8. Bus addresses are
  `phys + 0xC000_0000` per `soc/dma-ranges`, which stays valid on the 16 GiB board; only the property
  buffer must be below 1 GiB.
- The property buffer is a 64-byte-aligned static in `.bss`: at that point of boot there is no buddy
  allocator, no heap, and the Normal-NC memory attribute is not yet installed.
- Tags: set physical/virtual size, depth, pixel order, allocate buffer, get pitch. It requests a
  **virtual height of twice the physical** so a later panning implementation needs no reallocation,
  and falls back to a plain buffer (`RELEASE_BUFFER` + retry) if the firmware refuses.
- **Mapping.** The surface lands in 0–1 GiB, which the entry stub maps as one cacheable block that
  `map_4k` will not split. Rather than teach `ensure_table` to split blocks, the framebuffer is mapped
  at a dedicated VA, `0xFFFF_A000_0000_0000` — L0 slot 320, which the stub leaves empty — so fresh
  tables are built with the Normal Non-cacheable attribute.
- **Cache maintenance to the Point of Coherency.** The existing `arch_flush_cache_range` is
  `dc cvau` (Point of Unification), which is insufficient for a non-coherent DMA master like the
  scanout engine; `arch_dcache_clean_inval_range` (`dc civac`) was added. Substituting the old one
  produces stale-pixel corruption that looks like a mapping bug.
- Mapping, `reserve_range` and the cache sweep all go through **one** `BootInfo::framebuffer_bytes()`
  — the first version swept the full virtual allocation while mapping only `pitch × phys_height`,
  and faulted on the buffer's last word.
- Every receive loop has a fixed deadline. A drain loop that re-armed its deadline every iteration
  hung the boot silently and indefinitely on an all-zeroes mailbox window; it was found only by
  deliberately exercising the timeout path.

Fault injection in QEMU proved firmware clamping (asked 640×30720, got 640×2560, with mapping and
sweep tracking the clamped value), the tall → plain fallback, and a timeout degrading to serial-only
while still reaching `login:`.

**Still hardware-only:** whether the Pi 5 firmware honours `ALLOCATE_BUFFER` at all, the real HDMI
mode, pitch and pixel order, and Normal-NC coherency against a real scanout. The success trace on the
serial console, in order, is `[MBOX] base=` → `smoke code=0x80000000` with sane firmware revision and
board → `fb code=0x80000000 … virt=1920x2160` → `pitch=/tight=/v3d_linear_match=` →
`fbrb first=0xA5A55A5A last=0x5A5AA5A5` → colour bars on screen. `alloc_bus=0x00000000` or
`code=0xE0000003` means the firmware declined the tags (boot continues serial-only); `TIMEOUT` means
the address is backed but the VideoCore is silent; `[MBOX] base=` as the last line means a wrong
address, named by the following `[EXC] FAR=`. The leftmost colour bar must be **red**; if it is blue,
flip `PIXEL_ORDER_BGR` in `rpi_mailbox.rs` — serial cannot tell you this. HDMI must be plugged into
HDMI0 at power-on, because the firmware probes only then. `BAR_HOLD_SECS` in `kernel/src/main.rs`
(3 s) holds the test pattern and can go to 0 once settled.

Honest scope: BCM2712 has **no 2D blit or fill engine** — the HVS composites planes, it does not
rasterise. Console text, rectangle fills and glyphs stay on the CPU at every stage, and that is the
correct design, not a shortfall. Hardware can take scrolling (mailbox `SET_VIRTUAL_OFFSET` panning),
page flips and the cursor, plus all of OpenGL through V3D. The 1.58–1.82 s per line scroll figure in
an old `framebuffer.rs` comment predates the write-back shadow buffer and is stale; a scroll is now a
cached memmove plus a write-only blit, single-digit milliseconds. See
[graphics/console.md](../graphics/console.md).

## V3D scanout and the HVS

Mesa's `v3d` is a single-device driver: a GBM scanout surface is a v3d buffer object whose GEM handle goes
straight to `ADDFB2`. [drivers/src/v3d_scanout.rs](../../drivers/src/v3d_scanout.rs) is the Pi's `KmsBackend` for such
buffers and puts them on screen through one of three pluggable sinks. Nothing registers when no sink exists, so an
`ADDFB2` of a v3d buffer fails instead of looking usable. A present first waits for the buffer's last GPU job
(the GPU is not coherent with a CPU copy). With `pi.kms=1` or `2` ([Pi KMS](#pi-kms-pikms)) the HVS flip goes through `pi_kms` instead of `HvsPlane`, with the same copy-sink fallback.

| Sink | When | What it does |
|---|---|---|
| `HvsPlane` | The default when firmware channel 0 runs a matching one-plane list; `hvs.plane=0` opts out | Zero-copy scanout of the buffer by the HVS, paced by vblank |
| `FwCopy` | The fallback for a frame the plane cannot show | A pitch-converting copy into the firmware framebuffer (`kms_v3d::present`); needs a monitor at power-on for the mailbox to grant one |
| `Headless` | Opt-in, `v3d.headless=WxH` | A RAM surface: a present copies the buffer in and logs a frame count and CRC, read back from `/proc/v3d_headless`; the pixels from `/proc/v3d_headless_fb` (raw XRGB8888). No monitor needed, so a compositor can run on the real GPU and be checked over SSH |

**The HVS plane** ([drivers/src/hvs_plane.rs](../../drivers/src/hvs_plane.rs), layout from Linux rpi-6.12 `vc4_regs.h`,
D0 stepping). The firmware leaves channel 0 running a one-plane display list (unity scale, linear, XRGB8888).
The driver copies that list (8 words plus END) into one of two free display-list RAM slots, changes only the
address and pitch words, and writes the slot's start into `DISP0_LPTRS` once per flip; the HVS picks it up at the
next frame start. Nothing else is written: channel 1 and the firmware's own list stay untouched, and `restore()`
puts the firmware list back on a console switch, VT switch, panic or kexec. A buffer is scanned out only when it
matches the firmware plane (same size, XRGB rows, 16-byte aligned); the buffer is held until the HVS has certainly
left it. If the takeover or the first latch fails, the plane turns itself off and the copy sink takes over
(`[hvs] plane off, falling back to the copy sink`).

**Flip events follow the real latch.** A page-flip event is completed when the new list is the one the HVS runs,
and the driver learns the vblank phase from the instants it sees a latch. The first version set the phase to the
observation time, so one late worker poisoned every later prediction, and it looked only just before a predicted
boundary, then skipped a whole frame when the real boundary came later (the panel's true period is about
16.683 ms, not 16.667). Since lane hvsphase (2026-11-27):

- `next_check_at` gives each predicted boundary a window of +-(300 us + 0.2 % of the time since the phase was
  learned), looks at the window's start and then every 250 us until the window ends; before any latch is seen it
  polls every 1 ms.
- `latched_phase` adopts an observation that lies near a predicted boundary (so the phase tracks the real period)
  and keeps the grid point when the observation is far from every prediction (a busy worker), instead of
  poisoning the phase with the delay.
- `wait_latch` used to sleep with the state spin lock held; the lock is now released around every sleep and
  `queue` is serialised by a turn flag. The Pi's lock-sleep violation count went from 3 to 0. The v3d `wait_bo`
  op sleeps (a timed park) instead of yield-polling.

**`/proc/leandros_hvs`** (lane hvscount; write `reset` to zero it) shows what the flip path is doing: `live`,
`flips`, `waits`, `busy_refused`, `events`, `missed` (events later than one frame), the `late_bound` histogram (an
UPPER bound of event lateness, only for events with a pending observation before them), `late_unbounded`, the raw
`STATUS` ring and `latch_status`, `frame_period_ns`, `fence_wait_ns`, `takeover_ms` and `ksync_violations`. The
scan-line histograms are marked UNVERIFIED in the output: the STATUS bit layout is not confirmed. The pure timing
functions have host tests with a simulated latch (`drivers/v3d-tests`). One flip event of 8 ms or more
still shows after hvsphase, probably the takeover flip.

**`/proc/leandros_v3d`** (root only) shows where the GPU's time goes. First line: the V3D clock as the firmware has it
now (`set`, `measured`, `max`, Hz) and its throttle bits. Then, from boot on: count and `busy_us` of the bin, render, TFU
and CSD halves, `gap_us` (nothing on the GPU although the next job was queued: interrupt work, cache clean, page-table
switch, a dependency), `idle_us` (nothing queued), `queue_wait_us`, jobs and GPU time per process, and the last 96 jobs
one by one. Read it twice and subtract. `left_events` counts interrupts that found the queue lock held by a caller that
does not service the queue; they are handled when that caller is done instead of at the next tick.

**On a real monitor (2026-11-25).** M3 (frame copy), M4 (HVS zero-copy, 59-60 fps) and M5 (COSMIC on v3d)
passed on the first Pi: cubes and the desktop were seen. The monitor must be attached before power-on, because the
firmware sets up HDMI then. `ports/greetd/data/gpu-env` selects the v3d path when `/bin/gpuprobe gl` renders on
a non-software renderer and the Broadcom Vulkan ICD is in the image: GL is native `v3d`, and clients use wgpu on Vulkan
(`v3dv`), because wgpu's GLES backend cannot run on v3d (it needs vertex-shader storage buffers, which v3d does
not offer). The `v3dv` WSI needs a DRM display fd, and there is no separate display device, so a Mesa patch
([0003-v3dv-single-device-display-fd.patch](https://github.com/forain/leandros-apk/blob/main/leandros/mesa-leandros/0003-v3dv-single-device-display-fd.patch))
opens the v3d primary node as the display fd; see [graphics/mesa.md](../graphics/mesa.md). The 1080p60 pixel clock is
148500 kHz (lane pidisp: the firmware leaves `VERTA0.VFP` at 0 on the 2712 block, so the porch comes from the alt words). Measured on the card
kernel (lane pimeasure): over 13154 flip events of an idle desktop none was 8 ms or more late (worst 4.9 ms, `missed` 0); a Firefox WebGL
`requestAnimationFrame` page composites at 23.9 fps; a 20-minute soak (Firefox WebGL, terminal, files) showed no V3D reset or fault.
Open: YouTube and scroll frame rates (YouTube serves VP9, AV1 and H.264, none of which the Pi 5 decodes in hardware).

## Pi KMS (`pi.kms`)

[drivers/src/pi_kms/](../../drivers/src/pi_kms/mod.rs) is a real display driver for the BCM2712 HVS, pixelvalves and HDMI encoders, written from Linux
rpi-6.12 `vc4_*`. It is **off by default** and chosen with `pi.kms=N` on the command line (D0 stepping only; on anything else it logs `adopt refused` and
the older sinks above stay in charge). `v3d_scanout` routes a flip to it before it considers `hvs_plane`; if the driver dies or the first list does not latch
within 100 ms, it marks itself dead and the copy sink takes over. The pure parts (register map, display-list words, pixelvalve registers, timings, EDID,
DDC, clocks, plane and mode policy) are host-tested in `drivers/pikms-tests`. `/proc/leandros_hvs` gains `pikms:` lines (level, state, flips, latches, modes,
hotplug, CRTC B and plane counters, display-list usage, last error).

| `pi.kms=` | What it does |
|---|---|
| `0` (default) | Off: the `hvs_plane` sink above |
| `1` | **Adopt.** The firmware's timing, PHY, pixelvalve and clocks stay as booted. The driver takes over only the display list of HVS channel 0 (CRTC A = channel 0 / PV0 / HDMI0): a flip writes a fresh list for the buffer (zero copy), points `LPTRS` at it and completes its event when `DL.LACT` shows the list latched, with the PV0 vblank interrupt (SPI 101). The firmware's own list is never overwritten, so `LPTRS := firmware head` is always a lock-free way back (panic, VT switch, kexec) |
| `2` | **Modeset.** Adds everything below: EDID over the native DDC (`brcmstb-i2c`, E-DDC segment pointer), the sink's mode list, HDMI0 modesets, HDMI hotplug, planes, and HDMI1 as a second output |

What `pi.kms=2` provides:

- **Modes.** HDMI0 is DRM connector `HDMI-A-1`; the EDID modes are its mode list, so `cosmic-randr mode` switches 720p/1080p/1440p in roughly 80-100 ms
  (a modeset is the Linux sequence: PHY, firmware clocks, pixelvalve, HVS channel re-init; HDMI audio is paused around it and re-programs N/CTS for the new
  clock; a mode that fails to come up reverts to the previous one and then to the boot mode, which is also what a kexec restores). A mode with a side above 7680
  (the largest framebuffer V3D 7.1 can render, which the Mesa patch makes `v3dv` report) **and** larger than the boot mode is refused and not listed;
  `pi.kms.big=1` lifts that. `pi.kms.mode=WxH[@Hz]` makes one EDID mode the preferred one. A 4K@30 desktop runs.
- **Hotplug.** A `pikms-hpd` thread samples both ports' `HDMI_HOTPLUG` bit every 100 ms (interrupt-driven through the `aon_intr` controller, SPI 239, with the poll as
  a safety net) with a 200 ms debounce and a storm limit (6 changes in 10 s, then uevents are suppressed). A confirmed change re-reads the port's EDID, updates the connector
  and sends the `change card0 drm` uevent so `cosmic-comp` rescans. `pi.kms.hpd=off` disables the thread, `pi.kms.hpdirq=0` keeps the pure poll.
- **Planes.** CRTC A gets two overlay planes (zpos 1 and 2) and a cursor plane on top (up to 256x256 ARGB) after the primary in the same list; a cursor move rewrites
  only `POS0` of the live list, a geometry change builds a new one. The overlay zpos of CRTC A can be changed (stacking order in the list, cursor fixed on top;
  DRM `zpos` writable only where a backend opts in). Unity-scale linear XRGB/ARGB8888 only. Knobs `pi.kms.cursor=0` and `pi.kms.overlays=0`; `pi.kms.yuv=1` adds NV12/P030 video buffers to the overlays, `pi.kms.scale=1` scaling and mirroring (both off by default, untested on hardware).
- **HDMI1 as a second output (CRTC B).** An empty HDMI0 is reported disconnected only while HDMI1 has a monitor with a readable EDID (without any monitor `HDMI-A-1` stays connected, so there is always one display). `HDMI-A-2` on HVS channel 1 and PV1 (vblank SPI 110) with its own two overlays and cursor, `possible_crtcs` bit 1. HDMI0 and HDMI1 share
  the HSM and BVB firmware clocks; each modeset asks for what the faster of the two running ports needs. CRTC B runs only a mode of its sink whose pixel clock is the one HDMI0 runs now; every
  other mode is refused by the atomic check and not offered (at most four are listed). `pi.kms.crtcb=0` (or `pi.kms.hpd=off`) disables it.
- **The DRM core above it** treats the two CRTCs as one device: per-CRTC events and `OUT_FENCE_PTR`, refcounted vblank, and atomic commits touching both are all-or-nothing
  (every extra pipe's check, out fence and event is taken before anything is applied).

Display-list flips whose vblank fell past the predicted window are polled every 250 us instead of waiting a whole frame (lane pihvs2).
Test knobs: `pi.kms.modetest=<list>` (+ `.delay`, `.hold`, `.keep`), `pi.kms.planetest=<s>`, `pi.kms.hdmi1test=<s>`; the DRM-level checks are `drmsmoke --pikms-planes`
and `drmsmoke vblrate`. Not covered: scaling, tiled or compressed scanout formats, and HDR.

## GPU acceleration groundwork

The V3D path is designed and partly built; details of the Mesa side are in
[graphics/mesa.md](../graphics/mesa.md). Kernel pieces that exist:

- **Interrupt dispatch table** (`d84f5f8`): `arch/aarch64/src/gic.rs` gained `request_irq(id, f)`
  (register-then-enable, the only safe order), `enable_spi`/`enable_spi_edge`/`disable_spi` and a
  lock-free `[AtomicUsize; 512]` dispatch table. **512, not 64** — GIC-400 implements up to 480 SPIs
  and BCM2712's numbering reaches into the 200s. An unhandled SPI is masked after one log line,
  because an unclaimed level-triggered SPI otherwise livelocks the CPU.
- **DRM syncobj** (binary; timeline deliberately `ENOSYS` with `DRM_CAP_SYNCOBJ_TIMELINE = 0`,
  because a scalar approximation smoke-tests clean and then deadlocks Mesa), with an ISR-callable
  retire hook as the V3D seam.
- **A V3D ioctl surface** (`75cdbee`) with which Mesa walked its entire screen-creation contract
  in QEMU. V3D's ioctl numbers collide bit-for-bit with virtio-gpu's (`V3D_WAIT_BO == VIRTGPU_MAP`),
  so it is a separate dispatch selected per backend, never extra arms in the same `match`.
- Mesa 25.3.6 builds with the `v3d` gallium driver for aarch64 (`5a40318`); it needs no LLVM.

> **Superseded by the [V3D](#v3d-gpu) section below**, which records what was built and proven on hardware.
> The paragraph that follows is the original plan.

The remaining V3D work (GPU MMU, job queues and binner overflow, the ISR — an estimated 3,300–4,300
lines) is hardware-in-the-loop only: QEMU models no V3D anywhere. It is staged behind two cheap
milestones: reading `V3D_HUB_IDENT0` back as ASCII `"V3D"` with tech version 7 (proves discovery,
mapping, power domain and clock in one register read), then a deliberate MMU fault at VA 0 caught by
the ISR (proves page tables, MMU enable and the interrupt before any command list exists).

## HEVC decoder

The Pi 5 has one video decoder, for HEVC (no H.264, VP9 or AV1 hardware, so those stay software, and a YouTube page, which serves those codecs, is software
decode on this board). `CONFIG_RPI_HEVC=y` is set in `configs/rpi5_defconfig` (a `bool`, default `n` elsewhere). The pieces:

- **Core** ([drivers/src/rpi_hevc/](../../drivers/src/rpi_hevc/mod.rs)): the decoder block, its IOMMU and the firmware clock, a panic-free bitstream parser
  (`lib/hevcparse`), probability tables, SAND (NC12) frame layout and the Linux buffer sizing (`pu_coeff_sizes`, grow-and-rerun on overflow). One completion interrupt
  (SPI 98) wakes the caller, which sleeps inside the `QBUF` ioctl; one `JOB` lock serialises the core between both front-ends. `hevc.probe=1` runs a read-mostly probe;
  `hevc.test=intra|ipp|bpyr|all` decodes embedded x265 clips in the kernel.
- **V4L2 front-ends** on the kernel's memory-to-memory framework (`kernel/src/v4l2/m2m.rs`: multi-planar buffers, `CREATE_BUFS`/`PREPARE_BUF`, `EXPBUF` to dma-buf,
  `USERPTR` bounce copies, DMABUF import, events, dynamic-array controls with `QUERY_EXT_CTRL`, `/sys/class/{video4linux,media}`):

  | Node | Name | Kind |
  |---|---|---|
  | `/dev/video19` + `/dev/media2` | `rpi-hevc-dec` | **Stateless**, exposed exactly like Linux's `rpi-hevc-dec` (V4L2 request API, NC12 capture) |
  | `/dev/video20` | `rpi-hevc-dec (stateful)` | **Stateful**: HEVC on OUTPUT, NV12 on CAPTURE, the node FFmpeg's `hevc_v4l2m2m` and Firefox open |

  The stateful OUTPUT `sizeimage` scales with the frame (4 to 16 MiB) and honours a larger client request; a 10-bit (Main10) stream is refused at format negotiation unless `hevc.main10=2`
  (the stateless node offers no 10-bit format unless `hevc.main10=1`), which is the signal for software fallback. A capture `TRY_FMT` returns at least the requested size.
- **Userspace.** The aarch64 image carries FFmpeg 9.1 with the Raspberry Pi patches (the `rpi-ffmpeg9` APK from the LeandrOS APK repository provides and replaces the `ffmpeg-lib*` names, `libavcodec.so.63`; x86_64 stays on Alpine's FFmpeg). `ffmpeg -c:v hevc_v4l2m2m` (stateful) and
  `-hwaccel drm` (stateless) give frame CRCs identical to software decode across a matrix of streams (CTB 16/32/64, WPP, slices, scaling lists, QP and deblocking offsets,
  1080p and 2160p). Firefox 161 loads the fork as `libavcodec.so.63`, receives DRM_PRIME frames, and plays HEVC in MP4/MKV with the RDD process near idle (2.4 % of a core against 63 % in
  software); stock FFmpeg 9.1 does not negotiate DRM_PRIME and makes Firefox fall back after the first frame.

## PCIe and RP1

The Pi 5's USB, Ethernet, GPIO UART, fan PWM and LEDs all sit in the RP1 south bridge behind the BCM2712
`pcie2` root complex. It is `drivers/src/brcmstb_pcie.rs` (pure sequencing in `brcmstb_hw.rs`, host-tested)
plus `rp1.rs`, and as of `lane/pipcie-default` (2026-10-28) it is **on by default**; `pcie.rpi5=0` opts
out (the boot prints `[pcie] off (pcie.rpi5=0)`). `rp1.irq` stays default off. All RP1 registrations
(kexec quiesce hooks, USB controller list, `eth0`, fan) are reached only through `rp1::probe`, which runs
only when the link came up, so a failed bring-up registers nothing. The 2026-10-28 matrix on the Pi
(kexec trial to trial x3, `pcie.rpi5=0`, return to the previous kernel, 28-minute soak) found no bus
corruption, watchdog or panic.

Real-silicon findings that shaped it:

- **The firmware leaves the x4 controller in reset** (`pciex4_reset=1`), so a down link at hand-over is
  normal. An early stage-5 stall (`pipcie3`) was an RC register read-modify-write (`perst(true)`) issued
  while the bridge reset held the RC block: the AXI read never completes. Between assert and de-assert of
  the bridge reset only the reset block and a short delay are touched, as in Linux `brcm_pcie_setup()`.
  Each bring-up stage is announced on the raw UART before its first access (`pipcie2`), so a stall names
  its stage; `pcie.stop=N` stops after stage N and `pcie.reuse=1` reuses a link the previous kernel left up
  (for hand-over experiments).
- **RP1 BARs read all-ones** (`chip_id=0xFFFFFFFF`) because BAR sizing used sub-dword config writes, no BAR
  was placed, and the root-port memory window was therefore written closed. BARs are now sized with dword
  writes, placed, read back, and the window opened over them (`pirp1-bar`).
- **Bus mastering never turned on** because sub-dword config writes did not land; they are now dword
  read-modify-writes (`pigem-data`), which is what actually enables DMA for GEM and xHCI.
- **Payload size.** The root complex splits read completions at its own MPS while RP1 resets to 128 B, so
  256-byte DMA reads came back as malformed TLPs. RP1's MPS/MRRS now follow the root port (`pigem-tx`).
- **No bus master survives a kexec** (`pikexecdma`). The RP1 GEM kept receiving into pages the next
  kernel's buddy allocator had already handed out, which showed up as `[BUDDY] CORRUPT LINK` and as an
  EPOLL null write. Each engine is now stopped at its own registers (`dma_shutdown` hooks: RP1 GEM, xHCI,
  dma40), then `pcie2` is cut with PERST# and a bridge reset, and the next kernel starts with an early reset
  (`[pcie] early reset`, `[kexec] quiesced: dma40 xhci0 xhci1 gem pcie-perst`).
- RP1 clocks (`rp1_clk.rs`: PLLs read back, never reprogrammed; `clk_eth` 125 MHz, `clk_eth_tsu`/`clk_pwm1`
  50 MHz enabled only if off), RP1 GPIO (`rp1_gpio.rs`: function, pull, RIO output/input, active-low reset
  pulse) and the PWM fan, ACT/PWR LEDs and the KEY_POWER button (`pirp1`) hang off the same probe.

### Ethernet (GEM / macb)

`drivers/src/macb.rs` (+ `macb_hw.rs`, host tests in `drivers/macb-tests`) drives the Cadence GEM in RP1
with the BCM54213PE PHY (clause-22 MDIO, RGMII delays as Linux `bcm54xx_config_clock_delay`) and
registers `eth0` like r8169/e1000e. It is attached only by `rp1::probe`, and not at all if a GEM clock
cannot be enabled. Hard-won details:

- **Descriptor rings are Normal non-cacheable by default.** After a kexec the FDT is `linux,dummy-virt`,
  which made the non-coherent-DMA detection (which looked for `brcm,bcm2712|2711` in the DTB) come up
  coherent; rings then sat in write-back memory and RX stuck at slot 0 while the GEM reached slot 115.
  The kexec FDT now carries the non-coherent mode, and `macb.dma=n` selects the ring mapping explicitly
  (`pigem-coh`). Descriptor pages are invalidated behind the NC alias and a `dsb` precedes `TSTART`
  (`pigem-ring`).
- **TX recovery.** TSR `tfc|hresp` on large frame reads (see the MPS fix above), halted-transmitter
  recovery, `macb.burst=` / buffer knobs (`pigem-tx`), a tail-keyed watchdog and resync (`macb.fix1=0`
  disables; default on), and an opt-in polled `TSTART` re-ring (`macb.fix2=1`, default off: it did not help
  and issued thousands of spurious `TSTART`s). `/proc/net/nic` shows hardware counters.
- **Bulk send stall was above the NIC** (`pigem-bulk` refuted tail desync and lost `TSTART` on hardware).
  The vendored smoltcp 0.11 had no congestion window, so every `eth0` burst was a full 256 KiB window.
  `lane/pitcp` added Reno and CUBIC (`tcp.cc=none|reno|cubic`, default **cubic**; also `tcp.iw`,
  `tcp.rto_min_ms`, `tcp.sndbuf_kb`, `net.cadence_us`), `/proc/net/tcpsnd`, and `netd_pass_hist:` in
  `/proc/net/nic`. The lane records `eth0` bulk send going from 0.3 to 29 MB/s.

### USB (RP1 DWC3)

`dwc3_hw.rs` / `rp1_usb.rs` (`piusb`) set up RP1's two DWC3 cores in host mode (GCTL, core and PHY reset,
Linux's `axi-pipe-limit`, TX threshold and GUCTL1 quirks), turn VBUS on through RP1 GPIO 42 and hand each
to the existing xHCI driver with a DMA offset (`rp1::dma_addr`, `usb::platform::set_dma_offset`) because
RP1 sees system RAM at a different bus address. DMA buffers come from non-cacheable coherent `DmaBuf`s,
since this board is not DMA-coherent. The controllers join `usb_hcd`'s list so `quiesce_all` halts them
before a kexec. A failed endpoint is recovered by disabling only its slot (`xhcisafe`), not the controller.

## Wi-Fi (CYW43455 / brcmf)

The on-board CYW43455 sits on `sdio2` (`drivers/src/brcmf/sdio_host.rs`, a PIO-polled SDHCI host with no GIC
line) and is driven by `drivers/src/brcmf/` (chip, firmware, SDPCM, BCDC, `cfg.rs`, `netdev.rs`;
host tests in `drivers/brcmf-tests`). It exposes `wifi0` through the same radio manager as iwlwifi
(`wifi_mgr`; `/etc/leandros/wifi.conf` autoconnect and netctl profiles; `wifiscan` and `/proc/net/wifi` show
the BSS cache). The firmware (`cyw43455-sdio.bin`, CLM, NVRAM) is staged into the root by
Alpine's `linux-firmware-brcm`/`-cypress` (`ports/alpine/firmware.list`); `prepare-rpi5-sdcard.sh --wifi-ssid NAME` writes the credentials (the SSID is
never derived from the PSK file name: SSIDs are case-sensitive, and an early card used the wrong case).

**Multicast.** The CYW firmware drops group-addressed frames unless told otherwise, so `init` sets the `allmulti` iovar after the interface is up (lane nicmcast). Without it mDNS and IPv6 neighbour discovery never reached the stack (a Mac sending 30 datagrams to 224.0.0.251 produced +5 received frames before, +37 after). There is no per-group list: the chip passes all multicast and the network stack filters by joined group. The other NIC drivers already pass multicast (macb hash all-ones, e1000e `RCTL_MPE`, r8169 `ACCEPT_MULTICAST`, iwlwifi's pass-all `MCAST_FILTER_CMD` after association; `iwl.mcast=0` disables it).

How the bring-up works and why it looks the way it does:

- **Download order follows brcmfmac.** ALP clock only while downloading, KSO wake, CR4 halted and D11
  reset, code at RAM base `0x198000`, NVRAM (with its length-token word) at the top of RAM, both read back,
  CR4 released, then the HT clock requested with a **1 s** bound. The first version asked for HT before the
  write with a 15 ms bound and failed with `fw HT clock timeout` on a fresh chip.
- **Read-back must be word aligned.** With the 2_4B backplane flag the SDIO core drops address bits 1:0,
  so the old unaligned 256-byte tail sample (offset 609053 of a 609309-byte image) read shifted bytes
  and reported a mismatch although the write was fine (`pibrcmf-dl`). `peek`/`poke` and SDIO/download
  retry knobs let a boot be bisected over serial.
- **Runtime control file `/etc/brcmf.ctl`** is serviced once a second in every state (`status`, `scan`,
  `join [ssid=..]`, `diag [lines=N]`, `retry [knobs]`); `retry` winds the manager down and re-probes with a
  `WL_REG_ON` cycle. `/proc/net/nic` shows `wifi0` state, caps, join options and the RSN fields below, and
  `/proc/klog` plus `dmesg` carry the `[brcmf]` lines.
- **The firmware has no `idsup`, so the host runs the 4-way handshake.** Linux enables the in-firmware
  supplicant only when `cap` lists `idsup`; this 7.45.265 build does not (the early symptom was
  `BCME_UNSUPPORTED -23` on `sup_wpa`/`WLC_SET_WSEC_PMK`). `wifi_crypto::Supplicant` (shared with
  iwlwifi) takes the EAPOL frames, answers message 2/4 through the firmware data path, and installs PTK and
  GTK with `wsec_key`; the same again when the access point starts a new handshake on a running link.
- **AKM 6 / MFP.** The AP's RSN element is decoded at join. The auto choice is AKM 6 (SHA-256 KDF, AES-CMAC
  MIC, key descriptor v3, `wpa_auth` `0x8000`) if offered, else AKM 2 with MFPC if the AP and firmware
  both support it. IGTK is installed at key index 4/5. Knobs (all on `join`): `akm=auto|2|6`,
  `mfpc=auto|0|1`, `mfpr=auto|0|1`, `msg2ie=auto|ours|fw`, `wpaie=late|early|0`,
  `pm=auto|0|1|2` (power save; auto leaves the firmware's own, `fw_settings` shows it).
- **Power save is on (`brcmf.pm=2`, PM_FAST, as in Linux).** Wi-Fi and Bluetooth share one antenna. With power save off
  (the firmware's own setting, `brcmf.pm=auto`) the radio never leaves Wi-Fi, and a Bluetooth keyboard loses key
  presses and lags by seconds (seen 2026-12-27; gone with 2). `brcmf.btc=<n>` sets the firmware's sharing mode.
- **Message 2 echoes the RSN IE the firmware actually put in the association request**
  (`assoc_info` / `assoc_req_ies`). The firmware sets the PTKSA-counter bits itself, so an IE built from
  the profile differed and the AP rejected the handshake. Reading `assoc_info` into 8 bytes had returned
  `BUFTOOSHORT` on every join; with a 512-byte buffer 5 of 5 trial kexecs associated (`piwifiap`).
- **Failure classification.** A deauth with reason 1/2 and no message 1 re-send after message 2 is an AP
  rejection (BSS back-off, profile stays eligible), not a wrong key (`piprofile`). The manager keeps a
  per-boot rejected-BSS list with a 10-minute decay, and a profile is marked wrong-key only after verdicts
  on `wifi.wrongkey_bss` (default 2) distinct BSSes within 10 minutes (`piwifikexec`: one weak-BSS
  handshake timeout at -81 dBm had blocked the profile for the whole boot). 5 GHz is preferred
  (`wifi.prefer5=1`); `netctl watch --stamp`, started by init, stamps profiles on connect.
- **Kexec.** The CYW43455 keeps running across a kexec, and the kexec FDT has no `wifi@1` node. The kernel
  therefore powers the chip down on kexec, restart and power-off (disassoc, `WLC_DOWN`, host reset,
  `WL_REG_ON` held low across the jump), holds `WL_REG_ON` low for at least 100 ms at probe (200 ms default),
  and auto-retries once with 1 s off after a `chip`/`fw`/`clm`/`ver` failure. The MAC falls back to
  `brcmf.mac=` or the firmware's `smsc95xx.macaddr=` + 1 when neither the DTB nor the OTP tag is available.
- **Wedges.** A netd spin with interrupts off on a not-yet-built stack (`pirxwedge`), unbounded credit and
  control waits under steady RX (`piwifi-up`), and the SSH listener not being adopted by a late-built
  `wifi0` stack (`pisshrace`) were each fixed; the `piwedge` raw-UART diagnostics (`brcmf dp on|off|rx|yield`
  bisection, IRQ trail, stage markers) remain for the next one.

**No sleeping under a spin lock, no checkpoint under the radio lock.** The radio used to sit behind a spin mutex that was held across every radio operation, and the `/etc/brcmf.ctl` poll ran inside it; each VFS open then counted as an F2FS writer and could run a locked checkpoint (`F2FS_MOUNTS` holds of 56-200 s). The radio lock is now a sleeping mutex (`SharedRadio` is a `KMutex`), the control-file poll runs on the driver thread outside it (handed over through `CTL_PENDING`), and F2FS counts an open as a writer only with write flags and never runs a locked checkpoint for a caller that may not sleep. Measured on the Pi: bulk sync 0.4 to 0.7 MB/s, `F2FS_MOUNTS` holds 56-87 s down to 13 ms, no `[HUNG]` or `[WDOG]`. `brcmf` also builds as a module (`kmodport`; the `kmodsuite` regress suite loads and unloads it).

**WPA3-Personal (SAE).** The firmware (7.45.286) lists `sae_ext` and `mfp` but neither `sae` nor `idsup`, so SAE runs on the host through external authentication
(`EXT_AUTH_REQ` 187 and `EXT_AUTH_FRAME_RX` 188 events, the `mgmt_frame` and `auth_status` iovars) followed by the same host 4-way handshake with AKM 8. What made the
firmware answer at all was the event mask (set through `event_msgs_ext`, 25 bytes, as Linux's `brcmf_cyw_activate_events`), then `mgmt_frame` carrying the channel *number*
with two pad bytes (`packet_id` at 28, body at 32), waiting for each frame's TX status (event 189) and the Linux pre-join order (no `sup_wpa`, one `wpaie`, `wpa_auth`
twice, `join_pref`). Hash-to-element is what the real AP wants: the PWE is derived from PT, and message 2 of the host 4-way repeats the RSNXE the firmware put into its association
request (the firmware adds it itself; adding it through `vndr_ie` is refused). After the keys are installed the host authorises the AP (`WLC_SET_SCB_AUTHORIZE`), because without
`idsup` nobody opens the 802.1X port and the firmware drops all data (DHCP failed until that was added; WPA2 does not need it). A stale leave, `DISASSOC` reason 8 or a link-down
event before `EXT_AUTH_REQ` is swallowed and the join re-issued once, so a join made while associated to another BSS works. A host PMKSA cache backs firmware PMKSA reuse, but the
firmware asks for external auth on every reconnect, so a fast reconnect without the SAE exchange does not work on this chip; a join is a clean full exchange of about 280 ms.
`netctl connect SSID PASS --akm sae` forces it; the point arithmetic is complete and branch-free (masked selects) in `wifi_sae`.

Open: one AP rejected with reason 2 on every boot in the last lane note.

## DMA, GPIO and HDMI audio

- **dma40** (`drivers/src/bcm2712_dma40/`, `pidma40`): the BCM2712 40-bit DMA engine, with a pure control-block
  layer (32-byte `Scb`, memcpy chains, cyclic memory-to-FIFO rings with `D_DREQ`), interrupt or polled
  completion, channel selection and a boot self-test. Its DREQ numbers for hdmi0/hdmi1 depend on the stepping and come from the
  two DTBs: C0 `0x41fa000a`/`0x41fa0011` = 10/17, D0 (`bcm2712d0-rpi-5-b.dtb`) `0x41fa000c`/`0x41fa000d` = 12/13
  (`cb::hdmi_dreq_cell`; `hdmi.dreq=N` overrides). The only FIFO address is the CPU physical MAI_DATA; there is no 32-bit
  bus alias (it would be DRAM on >= 2 GiB boards).
- **GPIO / pinctrl / l2 intc** (`bcm2712_gpio.rs`, `pigio`): brcmstb `gio` and `gio_aon` banks, `pinctrl` tables
  for the C0 and D0 steppings generated from Linux by `scripts/gen-bcm2712-pinctrl.py`, and chained l2
  interrupt controllers. The stepping always comes from the chip id (SUN_TOP_CTRL); an unknown stepping
  refuses pin mux. D0 is what the Pi ships with; the card carries the BCM2712 D0 device tree and overlay
  (`pid0`, `pid0c`).
- **HDMI audio** (`drivers/src/hdmi_audio/`, `pihdmi-audio`): IEC958 subframes, MAI/ACR registers (the D0
  7-bit `VC6_D` threshold layout), audio InfoFrame, fed by a dma40 cyclic ring on hdmi0, registered as a
  PipeWire backend. A read-only probe (`hdmi.probe=0` disables) decides HDMI vs DVI, measured pixel clock
  and the audio gate first (`pihdmi-probe`). Audible output is still unconfirmed (the monitor used has no speakers).
  Lane hdmidreq (2026-11-25) addressed a restart loop seen on D0 silicon (not yet tried on the Pi afterwards):
  - The pacing check accumulates the DMA position (sampled every 500 us into an unwrapped total) and decides
    once after its window, so a racing engine can no longer pass by aliasing. It gets one full retry with
    the same DREQ cell; only when the stepping is unknown is the other stepping's cell tried, once, and never
    another FIFO address.
  - The stall policy is wall-clock (300 ms without movement; an unavailable position counts as nothing moved).
    After 5 restarts without progress, or a stall right after a client `SET_PARAMS` restart, the stream is
    **dead**: DMA and MAI stop, and input is drained through a null sink at the stream's own rate so the writer
    never blocks. One log line says why; the next `SET_PARAMS` or a re-train gives it one restart again.
  - Open follow-ups: the InfoFrame retry deadline, rate-meter accounting, and the `setup_intact` readback fallback.

## V3D GPU

The kernel V3D 7.1 driver (`drivers/src/v3d/`, design in `artifacts/notes/lane-piv3d-design-2026-10-26.md`)
was built in phases and armed from the Pi 5 probe: power and identification, MMU page tables and IRQ lines,
a real `SUBMIT_CL` queue (out-of-memory binner overflow, hang reset, multi-sync), `SUBMIT_TFU` and
`SUBMIT_CSD`, and scanout by a pitch-converting copy from a v3d BO into the firmware framebuffer
(`kms_v3d.rs`). `v3d.probe=1` climbs the whole ladder on the Pi and prints the identification line
(`ver=71 rev=10 cores=1 qpus=12 va=36 pa=36 clk=960MHz` in the lane note).

- **The power gate was wrong.** It required PM_GRAFX `POWOK`, but the 2712 firmware leaves GRAFX at
  `0x706d` (`POWUP|ISPOW|ISFUNC`, `POWOK` and `MRDONE` clear) with V3D answering behind it. The gate now
  requires the three bits that are set. The firmware's `SET_DOMAIN_STATE` is rejected on this board
  (`BadCode`); `v3d.pwr=fw` (off by default) tries it and `v3d.pwr=nogate` skips the island check.
  `v3d.pwr=rst` (off by default, not yet tried on the board) resets the whole block through PM `V3DRSTN`, as Linux's reset controller does, when the SMS keeps its interrupt (SPI 281) asserted after its own reset; the boot log then has `[v3d] sms rst`.
- **Mesa `v3d` renders GLES on the Pi** (`pigpu2`). It had fallen back to softpipe because the Pi root still
  carried the virtio-pci sysfs identity for card0/renderD128 and `pi-sync` skips `/sys/dev/char/226:*`.
  `scripts/pi-v3d-sysfs.sh` rewrites the identity to a platform device once per root. `es31test --fbo`
  and `vkprobe` ship in the aarch64 set. The display path for kmscube and the compositor is the
  [scanout section above](#v3d-scanout-and-the-hvs); kmscube also runs headless (57 fps, CRC checked).
- `kexec` quiesces V3D (`pikexecdma2`); `V3D` is a tristate (`y`/`m`/`n`) in the kernel-module work
  ([kernel/modules.md](../kernel/modules.md)). Proven on the Pi: `=y` and `=m` both run kmscube at about 60 fps, `vkprobe` and `es31test` pass; with `=m` the kernel image contains no `v3d_real`/`ClQueue`. `scripts/pi-gpu-smoke.sh` scores 5/5 on `=y` or `=m` with a monitor (run it with no compositor holding card0), 4/5 without one (the kmscube scanout needs a monitor; headless kmscube, `es31test` 4096/4096 and `vkprobe` 16384/16384 pass). The kernel half is a `kenv` seam plus a `KV3dOps` table, so the same driver builds in or as a module.
- **One GPU address space per DRM open** (lane v3dmmu). Each open of the render node gets its own V3D MMU page table over one global VA allocator; a job start switches the
  table, flushes the MMU cache and clears the TLB, a flush timeout resets to the kernel table, and an out-of-memory allocation never falls back to the shared table. The compute
  (`SUBMIT_CSD`) shader and uniform addresses are checked against the job's BOs (`v3d.csdcheck=0` turns it off), and `SUBMIT_TFU` returns `EINVAL` for a zero size, a missing
  destination BO or an address outside the job's BOs (an all-zero TFU job used to sweep-write the shared space). `v3dmmutest` is the device test.
- **`CREATE_BO` fails with `ENOMEM`, never `EINTR`.** libdrm retries `EINTR` forever, which once pinned a compositor render thread at 100 % when the 1024-BO table filled. There is
  no BO cap now (the 4 GiB window is the limit), VA is reserved for the requested size, and `/proc/drm/fence_stats` has a `v3d_va:` line (spans, bytes, peak, `create_bo_nomem`).
- **Lost interrupts.** A core or hub SPI that is asserted while `INT_STS` is empty is stuck: the driver names it (`core=281 stuck`) and polls from then on. The tick also sweeps
  `INT_STS` in IRQ mode so a lost done interrupt cannot hang every job (`v3d.sweep=0` disables that, for diagnostics). A kexec under GPU load used to leave `SMS_REE_CS.INTERRUPT` latched;
  V3D now quiesces GMP AXI traffic before the boot SMS reset and in the kexec shutdown.
- **Mesa limits for 4K.** `v3dv` reports 8192 and renders up to 7680 with `V3D_WEBGPU_OVERRIDE=1` (Mesa 26.3 and newer), which `gpu-env` exports on v3d (wgpu clients otherwise fail
  device creation on the 4096 limit). cosmic-comp's blur capture asks GL for a 4140x2460 texture at 3840x2160, so patch `0004` of the `mesa-leandros` package (an
  entry in Mesa's `drirc.d` defaults) raises the non-MSAA texture limit to 7680 for it; without that, every frame failed and the swapchain was re-created 40 times a second.

## KVM on the Pi

The Cortex-A76 cores of the Pi 5 have the virtualisation extensions and the GIC-400 has the virtual CPU interface, so a LeandrOS built with `CONFIG_KVM=y` is a
hypervisor on the real board. The kernel is not built that way by default (the KVM variant is a test variant; release images never use it):

```sh
./scripts/build-all.sh --arch aarch64 --rpi5 --kconfig kvm      # configs/kvm.config = CONFIG_KVM=y
```

- **EL2.** The firmware enters the kernel at EL2. A kernel without KVM drops to EL1 and installs a small **EL2 stub** (Linux's HVC ABI; boot line
  `[el] running at EL1 (EL2 stub)`) as `VBAR_EL2`, so a `kexec` can hand EL2 to the next kernel. A `CONFIG_KVM` kernel keeps EL2 with the host in VHE
  (`[el] running at EL2 (VHE)`) and offers `/dev/kvm`. All three kexec chains work on the real board with four CPUs each: non-KVM to KVM through the stub, KVM to KVM, and KVM
  to non-KVM (which drops to EL1 and installs the stub again). Constraints: TF-A must leave `SCR_EL3.HCE` set; `kexec -l` pings the stub and falls back to EL1 when
  it does not answer; and the first KVM kernel must be the one the firmware enters, that is the card's `kernel.img` or a good slot, because a kernel that was itself kexec'd
  from an EL1 kernel never reaches EL2. A kernel that was entered at EL2 with `E2H` set and the MMU on (Limine under QEMU `virtualization=on`) is also handled, as are CPUs without
  `FEAT_E2H0`, and a Limine boot with the host kept in VHE builds a 1 GiB EL2 identity map.
- **vGIC.** The Pi's GIC-400 is a GICv2: the KVM vGIC model drives its `GICH`/`GICV` frames (taken from the ACPI MADT or the device tree, with an rpi5 GIC-400 fallback; four list
  registers, maintenance interrupt 25) and maps the `GICV` frame into stage 2. QEMU on the Pi therefore runs guests with `gic-version=2`.
- **Hardware findings.** A stage-2 permission fault outside a stage-1 walk leaves `HPFAR_EL2` stale on the Cortex-A76, so the fault IPA is resolved with `AT S1E1R` as Linux's
  `__get_fault_info` does. Spectre-BHB mitigation on guest exit is chosen per CPU from its own `MIDR` and ID registers like Linux (the A76 uses the loop sequence, `[KVM] Spectre-BHB:` in the boot log).
  Stage-2 dirty logging restores write in place on write-protected leaves, there is a dirty ring, and the vGIC CPU-interface state is saved and restored, so a **live migration with QEMU's
  `dirty-ring-size=4096`** completes and the destination guest runs.
- **What runs.** `kvmtest all` passes 22 phases (0 failures, 2 skips); Alpine's QEMU 11.1 with `-accel kvm -cpu host -M virt,gic-version=2` boots the Alpine `linux-virt` kernel, also with
  `-smp 4`, virtio-blk and virtio-net over GICv2m MSI (disk read and write, DHCP, a 50-packet ping with no loss). A Pi that runs Linux instead is a KVM *host* for LeandrOS guests; that is a different
  arrangement, described in [virtual-machines.md](virtual-machines.md#aarch64-kvm-on-a-pi-5).
- **Limits.** No virglrenderer in that QEMU, so tests that need a virgl GPU fail or skip there; `kvmtest` is not in the Pi root and is staged by the test script (`kvmqemutest.py`).

## Board support: watchdog, panic, fan, identity

- **Watchdog** (`piwdt`). The BCM2712 PM watchdog (`brcm,bcm2712-pm`, `0x10_7d200000`) is armed at boot (since lane pisdmisc at the very top of `init_task_main`, before the PCIe, SD, Wi-Fi and V3D bring-ups, and only once) with
  its 15 s maximum and fed by cpu0's tick scan only while every busy CPU is still ticking and every idle one answers cpu0's kicks; a CPU stuck with
  interrupts masked therefore lets the board reset itself roughly a minute into the stall. `wdt.off=1`
  disables it. A serial reset (5x Ctrl-] or a BREAK) is also provided. After a kexec the FDT has no PM
  node, so arming now keys off the BCM2712 chip id plus a PM register sanity read (`piwdtdt`).
- **Firmware that stops answering** (`mboxdead`). All property calls go through `rpi_mailbox`: one message at a time, each with its
  own buffer, a 1 s limit that a task spends asleep (or with interrupt windows if it holds a spin lock). The first timeout logs one
  `[MBOX] firmware stopped answering` line; from then on calls fail at once and a harmless probe goes out at most every 1 to 60 s, until
  `[MBOX] firmware answers again`. Test hook, off by default: `mbox.dead=<start s>[,<length s>][,take]` makes the firmware seem to stop
  that long after boot; its messages are delivered afterwards, or lost with `take`.
- **Panic reset** (`piwdtpanic`). A panic used to leave the watchdog fed (the panicking CPU kept ticking).
  The panic handler now stops feeding and resets the board after `panic.reset=<s>` seconds (or Linux' `panic=<s>`; default 5; 0 =
  halt). `wdog.selftest=1|2` exercises the stuck-CPU and countdown paths.
- **Fan** (`piboard`, `rp1_fan`): the curve follows the DTB cpu-thermal trips, ticks every second, forces full
  speed at 85 C; `fan=auto|off|0..4`. `/proc/thermal` has a `fan:` line with state, level and RPM
  (the lane saw 40.2 C at state 0 and 52.9 C at state 1, level 75/255).
- **Identity.** The Bluetooth address is chosen by `bt.bdaddr=auto|dt|otp|keep|xx:xx:..`. On the Pi the
  OTP/firmware MAC tag fails (`[otp] mac=none`), so `auto` falls back to the Ethernet MAC from the firmware's
  `smsc95xx.macaddr` + 2 (Wi-Fi uses + 1). Changing the address invalidates existing bonds: re-pair once, or
  use `bt.bdaddr=keep`.
- **Undervoltage and throttling** (lane uvolt). The firmware's `GET_THROTTLED` word is polled from the board
  thread; a change is logged, and `/proc/thermal` has a `power:` line. `power.uvolt=off` disables it.
- **`/dev/mem`** (char 1:1, Linux `STRICT_DEVMEM` semantics): needs `CAP_SYS_RAWIO`; every range the firmware reports as RAM (the DT `/memory` nodes including reserved low RAM, and
  Limine's usable, reclaimable and kernel ranges; the kexec FDT carries them as `leandros,fw-ram`) is `EPERM` for read, write and `mmap`; device ranges are read and written
  through an uncached per-access mapping and mmapped uncached. There is no `/dev/kmem`. On the real Pi it reads `GICD_IIDR` (`devmemtest`).
- **Misc** (`pimisc`): hardware RNG (`rng200`, boot seed plus reseed source), firmware RTC read at boot and
  written back by `clock_settime`, AVS thermal reading, an `ondemand`-style ARM clock governor, and a device
  inventory (`artifacts/notes/pi5-device-inventory-2026-10-26.md`).

## Updating a running Pi over the network

Once the Pi has network and sshd, no SD swap is needed. The board's FAT partition is not mounted by
LeandrOS, so kernels live in the root at `/boot/pi/{trial,good,prev}/{kernel,initrd,info}` and are entered
with `kexec`; the firmware always boots the card's `kernel.img` (the factory kernel), which this flow never
writes, so **a power cycle is the recovery** and `pi-boot good` returns to the promoted kernel.

```sh
export LEANDROS_REMOTE=pi LEANDROS_PI_HOST=<pi-ip>
./scripts/build-all.sh --arch aarch64 --rpi5
python3 scripts/remote.py pi-deploy        # upload to /boot/pi/trial, kexec, wait, check uname -v
python3 scripts/remote.py pi-status        # slots, running kernel, cmdline
python3 scripts/remote.py pi-promote       # trial -> good (only while running from trial)
python3 scripts/remote.py pi-boot good     # after a power cycle; --append is per boot, not cumulative
python3 scripts/remote.py pi-sync          # update the root fs in place from the current build
```

- `pi-deploy` refuses an ELF whose lowest PT_LOAD is not `0x200000`. The firmware command line is kept
  (`--reuse-cmdline`); `--append` adds arguments for that boot only.
- **`pi-sync`** (`piuserland`) builds the root manifest with `LEANDROS_ROOT_MANIFEST` (paths, modes,
  sha256, symlinks), diffs it against the live root (`stat` then `sha256sum`), and uploads changed files
  as verified bundles with per-file atomic rename. Owners go by account name, not by number. Bundles of 2 MiB (`LEANDROS_PISYNC_BUNDLE`) took 96 s for
  46 changes versus about 25 minutes with one 64 MiB bundle. It requires `rg`, `grep` and `dmesg` in the build
  (`LEANDROS_PISYNC_ALLOW_MISSING=1` overrides). `--dry-run`, `--list` and `--plan-out` preview a sync.
- **Kexec on the Pi** needed several board-specific fixes: the firmware DTB's reserved `atf@0` range (BL31) is
  carried; the initrd is placed at `0x1000_0000` where the rpi5 kernel looks; GICv2 SGIs are cleared;
  secondaries are **parked in a mailbox loop** instead of `PSCI CPU_OFF`, because the Pi's TF-A never
  restarts a core after `CPU_OFF` (the new kernel saw `1 CPUs online`); and every bus master is stopped
  first (see above). `pi-boot` runs `kexec -e` in the foreground because a backgrounded one died with the
  SSH channel's SIGHUP. Before the jump the EL2 state is torn down (hypervisor and guest timers, PMU, `tlbi alle1`, the GICv2 `GICH` registers zeroed, `CNTKCTL` fixed) and V3D
  quiesces its GMP traffic; firmware property calls drain stale mailbox words before ringing the doorbell and accept only the echo of their own doorbell (a stale word once
  made the next kernel read the wrong answer), and the rpi mailbox ignores a stale doorbell echo left in flight across the kexec.
- **Serial fallback** (`piserialxfer`): `scripts/pi-serial-push.py <local> <remote>` pushes a file over the
  console to the in-guest `serrx` (framed, CRC-checked, go-back-N, sha256 verified, atomic rename), and
  `scripts/pi-serial-kexec.sh` pushes a kernel and initrd and kexecs. It refuses a port another process has
  open and never kills it.

### `scripts/device-update.sh`

`scripts/device-update.sh pi <expected-tag>` (or `laptop`) is the one-command form of build, deploy, verify and promote, run inside **one** device lock so the booted-trial check and the promote cannot be separated (the earlier wrong-promote incident). For the Pi: it refuses a build older than HEAD's commit, then `pi-deploy`, then checks that ssh works, that the booted slot is `trial` and its `info` begins with the current commit, that `uname -v` contains the tag, that the kernel log has no panic, WDOG or oops line, prints `/proc/leandros_sd`, and only then runs `pi-promote` and confirms `good` is the new commit. Any failed check exits 1 and the previous good stays; after a power cycle `pi-boot good` returns to it. It never changes the default boot entry and never prints a command line or secret. Build the Pi kernel with `--rpi5` (never `RPI5_USBROOT`). The laptop form is described in [pc.md](pc.md#updating-the-laptop-kernel).

Options: `--trial-only` runs the same deploy and every check inside the same lock hold but **never promotes** (it prints `TRIAL OK (not promoted)`, checks that `good` did not change, and the trial boots once); `--append ARGS` adds command-line arguments to the trial boot only (a Pi kexec is per boot anyway). `--persist ARGS` and `--via-linux` are laptop-only.

## Init without a GPU, and background daemons

`lane/piinit`: init runs a GPU pre-check (`/bin/sh -c '. /bin/gpu-env ...'`, 120 s bound, skipped when
`dm.precheck=0` or when `/proc/nvrm_state` is not `absent`). Exit 78 prints a `NO GPU` banner once and
init does not start greetd or the stray sweep, which is the Pi's normal state until a display path exists.
`bthid` starts without `/dev/hci0`; `btd` and `netctl watch` are supervised daemons (see
[servers/bluetooth.md](../servers/bluetooth.md#supervision)). `userland/grep` is a grep/egrep/fgrep shim
over `rg`.

## The `raspi4b` QEMU path

`./scripts/build-all.sh --arch aarch64 --raspi4b` plus `./scripts/run-qemu.sh --raspi4b` boots the
kernel on QEMU's BCM2711 model (`-machine raspi4b -m 2G -smp 4`, fixed SoC, GIC-400). It exists
because no QEMU version models the Pi 5, and it makes two things testable for free: the SDHCI driver
against QEMU's generic SDHCI model, and the whole mailbox protocol (`bcm2835-property` +
`bcm2835-fb`). The split to remember is **QEMU proves the protocol, hardware proves the memory
system** — TCG has no caches, so every Normal-NC or `dc civac` coherency bug is invisible there.

The `raspi4b` SDHCI base address was wrong in the tree for a long time: `0xfe340000` instead of
`0xfe300000`. Both report an identical capability register (`0x052134b4`), which is why the empty
controller looked healthy and "CMD8 always times out" was blamed on QEMU's block backend. Reading
`PRESENT_STATE` (`0x…24`) at each address settled it: Card Inserted is 1 only at `0xfe300000`.
`dbg()` was also a silent no-op on `raspi4b` until it was pointed at BCM2711 UART0 (`0xFE201000`).

## Lessons from the bring-up

- **Green QEMU runs are evidence about logic, never about hardware.** When touching early boot,
  MMU/cache setup, linker scripts, load addresses, or any lock reachable before userspace, ask what
  QEMU emulates away. See [development/methodology.md](../development/methodology.md).
- **Bisect with a known-good vendor kernel early.** One boot of the stock `kernel_2712.img`
  validates the cable, connector, baud rate, card and firmware together; trying it late cost several
  cycles, and it is what exposed the refused-load signature.
- **A `Loading '<file>' …` line with no matching `Read <file> bytes …` line is a refused load.** The
  firmware never reads the file, so changing its header, size or flags makes no difference.
- **A filesystem that mounted is not a filesystem that is intact.** Early boots mounted the card's
  F2FS and issued checkpoint writes while the SDHCI controller was wedged. The volume still mounted
  and `pivot_root` succeeded, but directory lookups were broken, so `execve` failed for `/bin/login`,
  `/bin/shell` and `/bin/brush` while SD I/O reported zero errors. A full re-prep fixed it. When I/O
  has been failing, re-image before debugging further up the stack.
- Two hypotheses were checked and **refuted** during the hunt, and should not be chased again:
  kernel-image/userland VA overlap (user tasks get their own page-table root; the overlap is virtual
  only), and a missing framebuffer swallowing output (`console_write_user` goes straight to serial).
- The iteration loop is manual — the card moves physically between the build host and the Pi — so
  every diagnostic that saves a boot is worth adding: the early exception vectors, the bounded waits
  with stage markers, the `uart_2ndstage` narration, and the `EARLY_PUTC` macro kept (unused,
  documented) in the entry stub because it is the only way to see anything from there.

## Limitations and open work

- The desktop renders; one flip event of 8 ms or more still shows at start-up (probably the takeover flip), and YouTube and scroll frame rates are not measured.
  The monitor must be attached at power-on. `pi.kms=2` is opt-in and has been exercised with one HDMI0 monitor; HDMI1 as CRTC B has only been
  checked for no regression on HDMI0, and no scaling or tiled scanout exists.
- HDMI audio output has not been confirmed by ear; D0 uses DREQ 12/13 and the pacing check plus a clean `sndtest` are the proof that
  data flows.
- Wi-Fi: one AP rejects with reason 2 every boot; weak-signal BSSes still produce handshake timeouts (now back-off, not a blocked profile); WPA3 has no
  PMKSA fast reconnect on the CYW43455.
- HEVC: Main10 and every other codec decode in software.
- KVM: the first KVM kernel must be entered by the firmware (see [KVM on the Pi](#kvm-on-the-pi)); a rare live-migration restore hang seen in an early soak was not reproduced in a later 10-round one and is not root-caused.
- Bluetooth reconnect: the 8BitDo Lite 2 gamepad auto-reconnected on the good kernel `f51a46029ffb` (2026-10-28,
  user-confirmed); other pads are unverified; see
  [servers/bluetooth.md](../servers/bluetooth.md).
- Single block device: the SD card. There is no home partition on it, so the fstab's `LABEL=leandros-home`
  mount of `/home` fails (`nofail`) and `/home` is the root's own.
- `deploy-rpi5.sh` writes an ELF and a `kernel=kernel.elf` config (see above); the network flow replaces it
  for everything except `kernel.img` itself, which still needs a card swap.
- OTP/firmware MAC tag read fails on the Pi 5 firmware (`GET_BOARD_MAC_ADDRESS`); cause not found.

## Code and tests

- Build and card scripts: [scripts/build-all.sh](../../scripts/build-all.sh),
  [scripts/prepare-rpi5-sdcard.sh](../../scripts/prepare-rpi5-sdcard.sh),
  [scripts/deploy-rpi5.sh](../../scripts/deploy-rpi5.sh),
  [linkers/aarch64-direct.ld](../../linkers/aarch64-direct.ld)
- Drivers: [drivers/src/sdhci.rs](../../drivers/src/sdhci.rs),
  [drivers/src/blkdev_sdhci.rs](../../drivers/src/blkdev_sdhci.rs),
  [drivers/src/rpi_mailbox.rs](../../drivers/src/rpi_mailbox.rs)
- Arch: [arch/aarch64/src/uart.rs](../../arch/aarch64/src/uart.rs),
  [arch/aarch64/src/gic.rs](../../arch/aarch64/src/gic.rs),
  [arch/aarch64/src/smp.rs](../../arch/aarch64/src/smp.rs),
  [kernel/src/main.rs](../../kernel/src/main.rs) (`INITRD_PHYS`, PCIe off, mailbox, `BAR_HOLD_SECS`)
- RP1 / network / board: `drivers/src/brcmstb_pcie.rs`, `rp1.rs`, `rp1_usb.rs`, `macb.rs`, `dwc3_hw.rs`,
  `bcm2712_dma40/`, `bcm2712_gpio.rs`, `hdmi_audio/`, `v3d/`, `v3d_scanout.rs`, `hvs_plane.rs`, `rpi_misc.rs`, `rpi_pm.rs`, `brcmf/`
  (host tests: `drivers/brcmf-tests`, `macb-tests`, `dwc3-tests`, `rp1-tests`, `bcm2712-tests`),
  `scripts/remote.py` (`pi-*`), `scripts/pi_card.py`, `scripts/device-update.sh`, `scripts/pi-serial-push.py`, `scripts/pi-v3d-sysfs.sh`,
  `kernel/src/tryboot.rs`, `userland/espctl/src/picard.rs`, `drivers/src/pi_kms/` (host tests `drivers/pikms-tests`), `drivers/src/rpi_hevc/` (`drivers/hevc-tests`),
  `kernel/src/v4l2/`, `arch/aarch64/src/hyp.rs` and `kvm/` (host tests `kvm/host-tests`)
- Regression: the `raspi4b` boot (`run-qemu.sh --raspi4b`) for SDHCI and the mailbox; the aarch64
  `--direct` QEMU boot, the only QEMU path that exercises the entry stub's cache/TCR/PUD code (Limine
  branches around it). Real-board verification is a serial capture showing the prompt.

## See also

- [README.md](README.md) — targets and hosts
- [kernel/arch-aarch64.md](../kernel/arch-aarch64.md) — exception vectors, GIC, timer, PSCI
- [graphics/mesa.md](../graphics/mesa.md) — the `v3d` Mesa build and its kernel contract
- [servers/bluetooth.md](../servers/bluetooth.md) — `/dev/hci0`, `btd`, `bthid`, the Pi UART bring-up
- [kernel/modules.md](../kernel/modules.md) — Y/M/N gating of drivers
- [servers/filesystems.md](../servers/filesystems.md) — F2FS and the block layer
