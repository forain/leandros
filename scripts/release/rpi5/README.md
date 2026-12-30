# The Raspberry Pi 5 release image

`scripts/release/rpi5-image.sh --version V --out DIR` builds `DIR/leandros-V-rpi5-aarch64.img.xz` and
`DIR/leandros-V-rpi5-aarch64.img.xz.sha256`. The image is written to an **SD card** with Raspberry Pi Imager
("Use custom") or `dd` and boots a Raspberry Pi 5 into the live system: the desktop on HDMI, a login on the
debug serial port, the same programs as every other LeandrOS root.

| File | What it does |
|---|---|
| `../rpi5-image.sh` | the whole build: inputs, `build-all.sh --arch aarch64 --rpi5`, boot files, image, checks, xz, sha256 |
| `boot-files.lock`, `fetch-boot-files.sh` | the device tree, its overlays and their licence text: sha256 and URL at a fixed commit, fetched and checked |
| `config.txt`, `cmdline.txt` | the firmware configuration and the kernel command line; `scripts/prepare-rpi5-sdcard.sh` writes the same `config.txt` and uses the same pins |
| `mkimage.py` | MBR, FAT32 boot partition (mkfs.vfat and mtools) and the f2fs root, without root rights; same inputs give the same image |
| `check-image.py` | what can be proven without a board (below) |
| `known-test-keys.txt` | hashes of the private keys that are published test vectors in packaged libraries |
| `absent-ok.txt` | the inputs left out of this image on purpose, each with its reason |
| `image-test.sh` | tests of these tools with made-up parts (no build, no network); part of the `hostunit` suite |
| `../THIRD-PARTY.md` | every file in the image that is not built from our sources: source, sha256, licence |

## Layout

```
MBR (disk signature derived from the version)
p1  FAT32, 512 MiB, label RPI5BOOT   config.txt cmdline.txt kernel.img initrd.cpio bcm2712-rpi-5-b.dtb
                                     overlays/{overlay_map.dtb,bcm2712d0.dtbo} licences/ THIRD-PARTY.md README.txt
p2  f2fs, label leandros-root        the root, as long as its file system
```

This is the layout `scripts/prepare-rpi5-sdcard.sh --boot-mode direct` writes, which is the one proven on the
board, with three differences that a board has not seen yet: no `start4.elf`/`fixup4.dat` (a Pi 5 does not
read them, see `../THIRD-PARTY.md`), the files are put on the FAT with mtools instead of through a mounted file system,
and p2 ends with its file system instead of at the end of the card.

## One image for SD and USB: no, SD only

The kernel picks its block layer when it is compiled. With the SD driver built in (`configs/rpi5_defconfig`)
it knows the SD card and nothing else: a USB disk or an NVMe disk is never registered
(`drivers/src/blkdev_sdhci.rs`, `register` answers `Unsupported`). Without the SD driver
(`configs/rpi5_usbroot_defconfig`) it has the registry for USB disks and no SD card. The firmware cannot choose
between two kernels by the medium it started from either: `config.txt` has no filter for that (its filters are
the model, the serial number, a GPIO, the EDID, `tryboot`, and the boot variables `boot_partition`, `partition`,
`boot_arg1`, `boot_count`, `bootvar0`, `cust_otpN`). The SD driver as a module would give one kernel both, and
modules are not used on this board.

So the release is the SD configuration: it is the one that has run on the board for months, the card slot is
where Raspberry Pi Imager users put an image, and nothing the image relies on can collide (below). Written to
a USB stick the image does not come up: the firmware loads the kernel from the stick, and the kernel then
waits for an SD card that is not there.

A second image for USB sticks would be `RPI5_USBROOT=1` with `root=PARTUUID=`; it is not built here because
that kernel has never been started by the firmware from a stick's own boot partition, and every stick
written from one image would carry the same PARTUUID.

## What the installer can do on this board: nothing yet

`leandros-install` and the installer window are in the image, as in every root. On a Raspberry Pi 5 started
from this image an install cannot work, for these reasons, in the order they stop it:

1. **No target disk exists.** The SD kernel registers no USB and no NVMe disk (above). `leandros-install list`
   has no disk to offer.
2. **No NVMe at all.** The board's own PCIe port for an NVMe HAT (`pcie1`) has no driver; only the link to the
   RP1 chip (`pcie2`) is brought up.
3. **The installer does not know the boot disk.** It looks for `root=PARTUUID=` on the command line and for an
   ESP on a GPT disk (`install.rs`: "cannot identify the boot disk", "the boot disk has no ESP"). The card has an
   MBR, a FAT boot partition and `root=LABEL=`.
4. **The copied boot partition would name the wrong root.** The installer rewrites `root=` in every `*.conf`
   (Limine); the Pi's command line is `cmdline.txt`, which it copies unchanged.
5. **A disk it wrote could not be started from.** The firmware can start from USB or NVMe, but the kernel it
   would load there is the SD one (1).

None of these is small: 1, 2 and 5 are kernel work (the SD driver in the runtime disk registry, a driver for
`pcie1`), 3 and 4 are a Pi mode of the installer. Until then the card is the system: the live session writes
to the card's root, and what is saved there stays.

## Size of the image

Measured with version `0.0.0-w9`: 4,895,801,344 bytes raw (4669 MiB: 512 MiB boot partition, the rest the root, about
half of it free), 604,790,840 bytes as `.img.xz` (576 MiB; a release asset may have 2048 MiB). The script prints both
numbers for each build and fails above the limit.

## Size of the root: fixed, it does not grow

Nothing in the tree grows an f2fs file system or makes a home partition on the first start. The root file
system is as long as the image builder made it (twice its content, so about half is free), whatever the size
of the card; the rest of the card stays unused. `/home` is a folder of the root (the `LABEL=leandros-home`
line of fstab is `nofail`). A larger root needs either `LEANDROS_F2FS_SIZE_MIB` at build time (the image then
needs a card of that size) or a first-start step that does not exist yet.

## Identity

- No ssh host key, machine id or DHCPv6 identifier is in the image; sshd, the dbus service and `netctl` make
  them on the first start (`check-image.py` reads the file list of the root for this).
- No Wi-Fi network, no `authorized_keys`: `rpi5-image.sh` stops when a variable that stages such a file is set.
- Accounts: `leandro`/`leandro` and `root`/`root`, the published defaults (the check computes the hashes and
  compares). sshd accepts a password equal to the user name only in an image marked for a virtual machine
  (`leandros.vmimage=1`), and the check refuses that mark in `cmdline.txt`; so over the network these passwords
  open nothing.
- Partition identifiers: the root is found by its f2fs label and the board has one card slot, so the disk
  signature and the FAT volume id (both derived from the version, the same on every card of a release) are not
  relied on. The f2fs UUID is the same on every card too and nothing reads it.

### Build paths

Rust programs carry the paths of their sources (panic locations): without a remedy the folder of the checkout and
of the cargo registry below the builder's home folder. `rpi5-image.sh` builds with cargo's `trim-paths` (nightly,
switched on through the environment, so every crate's own build script gets it), which shortens them to the
package's name and version. `check-image.py --forbid` then searches the whole image for the home folder, the
checkout folder and the host name of the build machine and fails on any of them. `RPI5_IMAGE_TRIM_PATHS=0` builds
without the remedy and `RPI5_IMAGE_PATHS=warn` only shows the counts; both are for trials, not for a release.

greetd is taken from a cache keyed by its sources; a trimmed build has its own (`greetd-lane-trimmed`). Test programs
that only a developer's machine has prebuilt carry paths too. `absent-ok.txt` names them with the inputs that may
not be passed on (game data): what it names is left out of the image also when the machine has it.

### Private keys in the scan

A packaged crypto library carries published test vectors for its self-tests, among them complete private keys in
PEM form. `known-test-keys.txt` lists them by hash with the library they are in; any other private key in the image,
of whatever kind, fails the check. When a package update brings a new vector the check names its kind, place and
hash: find it in the library of the signed package before adding the line.

## What the check proves without a board

`check-image.py` (run by `rpi5-image.sh`; `--help` lists the groups): the partition table; the boot
partition's files, their pins, that `config.txt` loads the flat kernel at `0x200000` and the initrd at
`0x10000000`, that nothing else is on it; that p2 is the built f2fs image, labelled `leandros-root` (the kernel
writes only to a card with that label), clean for `fsck.f2fs`; that no identity, credential, filled log, firmware
outside the list or file that may not be passed on is in the root; and a scan of every byte for password
hashes, private keys and the builder's paths.

It cannot prove that the firmware accepts the card, that the kernel finds the root on it, or anything a driver
does. That needs the board.

## Trying the image on a board

Needed: a Raspberry Pi 5, an SD card of 8 GB or more whose content may be lost, a monitor on HDMI0 and a USB
keyboard; better also a 3.3 V serial adapter on the 3-pin debug connector (115200 8N1) and a network cable.
The board's EEPROM is not changed by any step.

1. Check the download: `sha256sum -c leandros-V-rpi5-aarch64.img.xz.sha256`.
2. Write the card. Either Raspberry Pi Imager: device "Raspberry Pi 5", OS "Use custom", pick the `.img.xz`,
   and answer **no** to "apply OS customisation settings" (they are for Raspberry Pi OS). Or, with the card as
   `/dev/sdX` (check with `lsblk`, it is erased):
   `xz -dc leandros-V-rpi5-aarch64.img.xz | sudo dd of=/dev/sdX bs=4M conv=fsync status=progress`
3. Connect the monitor **before** power (the display is set up once, at start), the keyboard, the cable, the
   serial adapter. Put the card in. Power on.
4. Serial, first seconds: the firmware names each file it reads. Expected: `config.txt`,
   `bcm2712-rpi-5-b.dtb`, on a D0 board also `overlays/overlay_map.dtb` and `overlays/bcm2712d0.dtbo`,
   `cmdline.txt`, `initrd.cpio`, `kernel.img`, each with a "Read ... bytes" line, and no stop for a missing
   `start4.elf`. Then the kernel's lines, `[pifw] firmware boot: partition=1 tryboot=0`, the root mount and
   `login:`. On the monitor: the greeter, then the desktop after logging in as `leandro` / `leandro`.
5. As root on the serial console (`root` / `root`), note the output of:
   - `cat /proc/cmdline` (has `root=LABEL=leandros-root`) and `cat /proc/leandros_sd` (`state=granted`, `own`)
   - `df -h /` (size and free space of the root) and `lsblk`
   - `ls -l /etc/ssh/ssh_host_ed25519_key /etc/machine-id` (both made at this first start)
   - `ip addr` (an address on `eth0` with the cable in), `wifiscan` (networks seen), `ls /dev/hci0`
   - `leandros-install list` (expected: no disk it can install to)
6. Persistence: `echo trial > /root/trial; sync; reboot`. After the restart `cat /root/trial` prints `trial`,
   and the host key and machine id are the ones of step 5.
7. Identity of a second card: write the same image to another card, start it, compare `cat /etc/machine-id`
   and `cat /etc/ssh/ssh_host_ed25519_key.pub` with the first card. Both must differ.
8. The stated limit: write the image to a USB stick, start the board with the stick and without a card.
   Expected: the firmware's lines and the kernel's first lines appear, then the wait for the root ends without
   one. Note what the last lines say.

Report: board revision and memory (first firmware lines), the bootloader date, each step with pass or the
lines that differ. A step that fails in 4 before the kernel's first line is a matter of the three differences
named under "Layout"; the fastest cross-check is a card from `scripts/prepare-rpi5-sdcard.sh --boot-mode direct`
of the same build.
