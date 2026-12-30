# The Raspberry Pi 5 release images

`scripts/release/rpi5-image.sh --variant X --version V --out DIR` builds one image and its `.sha256`:

| `--variant` | File | What it is |
|---|---|---|
| `sd-desktop` | `leandros-V-rpi5-sdcard-desktop.img.xz` | an installed system on the SD card: the desktop on HDMI |
| `sd-text` | `leandros-V-rpi5-sdcard-text.img.xz` | an installed system on the SD card without any graphical program: a console login |
| `usb` | `leandros-V-rpi5-usb-installer.img.xz` | a live desktop from a USB stick, with "Install LeandrOS" on it; the stick is never written |

An image is written with Raspberry Pi Imager ("Use custom") or `dd`. All three have a login on the debug serial port.

| File | What it does |
|---|---|
| `../rpi5-image.sh` | the whole build: inputs, `build-all.sh --arch aarch64 --rpi5`, boot files, image, checks, xz, sha256 |
| `boot-files.lock`, `fetch-boot-files.sh` | the device tree, its overlays and their licence text: sha256 and URL at a fixed commit, fetched and checked |
| `config.txt`, `cmdline.txt`, `cmdline-usb.txt` | the firmware configuration and the kernel command lines (card, stick); `scripts/prepare-rpi5-sdcard.sh` writes the same `config.txt` and uses the same pins |
| `mkimage.py` | MBR, FAT32 boot partition (mkfs.vfat and mtools) and the f2fs root, without root rights; same inputs give the same image |
| `check-image.py` | what can be proven without a board (below) |
| `known-test-keys.txt` | hashes of the private keys that are published test vectors in packaged libraries |
| `../text-profile.txt`, `../../imageprofile.py` | what the text root keeps: the packages and programs to start from, the rest follows from their dependencies |
| `absent-ok.txt` | the inputs left out of this image on purpose, each with its reason |
| `image-test.sh` | tests of these tools with made-up parts (no build, no network); part of the `hostunit` suite |
| `../THIRD-PARTY.md` | every file in the image that is not built from our sources: source, sha256, licence |

## Layout

```
MBR (disk signature derived from the version and the variant)
p1  FAT32, 512 MiB, label RPI5BOOT   config.txt cmdline.txt kernel.img initrd.cpio bcm2712-rpi-5-b.dtb
                                     overlays/{overlay_map.dtb,bcm2712d0.dtbo} licences/ THIRD-PARTY.md README.txt
p2  f2fs, label leandros-root        the root, as long as its file system
```

This is the layout `scripts/prepare-rpi5-sdcard.sh --boot-mode direct` writes, which is the one proven on the
board, with three differences that a board has not seen yet: no `start4.elf`/`fixup4.dat` (a Pi 5 does not
read them, see `../THIRD-PARTY.md`), the files are put on the FAT with mtools instead of through a mounted file system,
and p2 ends with its file system instead of at the end of the card.

## The text image

`sd-text` is made from the same finished build: the image builder runs a second time with `LEANDROS_IMAGE_PROFILE=text`.
`scripts/release/text-profile.txt` names the packages and programs to start from (shell, network, ssh, apk, sound tools,
podman, tailscale and so on). `scripts/imageprofile.py` adds what they need, by the dependencies in the package lock and by the
libraries each program names, and leaves out everything else. A package goes as a whole and is taken out of the apk database
too, so the database says what is there and `apk add` installs a missing one. A program that stays and lacks a library stops
the build. What was left out is in `<root image>.left-out`, by package.

Not everything graphical comes back with `apk add`: COSMIC, the greeter and Mesa are parts of this image build and not
packages. Who wants the desktop writes the desktop image.

The suite `textroot` (`textroottest.py`) boots this root in QEMU on aarch64: login, first password, the loader over every
dynamic program, services, apk.

## The USB image

It has the kernel and the boot files of the card images; the rest differs:

- `cmdline-usb.txt` has `leandros.live=1`: the stick is mounted read-only below a file system in memory, and
  `scripts/release/iso/live-setup` (the same as in the PC image) makes the session and puts "Install LeandrOS" on the desktop.
- Its accounts are locked. The session logs in by itself; the installer asks for the account of the installed system.
- `leandros-install` erases the disk that is chosen (the SD card or another USB disk), makes the Raspberry Pi layout with a
  home volume in the rest, and copies the stick's system to it without the live parts.

Every image names its root `PARTUUID=<disk signature>-02` and not by the f2fs label: a LeandrOS card in the slot has the
same label, and with two of them a label names neither. Two media written from the same image have the same signature: use
one at a time. The board starts a card in the slot before a USB disk (EEPROM default `BOOT_ORDER=0xf41`).

NVMe is not a target: the board's port for an NVMe HAT (`pcie1`) has no driver.

## Size of the image

Measured with version `0.0.0-w9`; the boot partition is 512 MiB of each, the rest is the root:

| Variant | Raw (smallest card or stick) | Root | `.img.xz` | Time after the build |
|---|---|---|---|---|
| `sd-text` | 1,263,534,080 bytes (1205 MiB) | 692 MiB | 85,133,520 bytes (81 MiB) | 28 s |
| `sd-desktop` | 4,899,995,648 bytes (4673 MiB) | 4160 MiB | 604,936,492 bytes (576 MiB) | 78 s |
| `usb` | 3,473,932,288 bytes (3313 MiB) | 2800 MiB | 389,404,520 bytes (371 MiB) | 64 s |

A release asset may have 2048 MiB. The script prints these numbers for each build and fails above the limit. One build
serves all three (`--skip-build` for the second and third).

## Size of the root: fixed, it does not grow

The root file system is as long as the image builder made it (twice its content, so about half is free), whatever the size
of the card; the rest of the card stays unused. `/home` is a folder of the root. Why the first start does not change that:

- A mounted f2fs cannot grow here, and growing one offline moves its metadata: a power cut in the middle loses the root.
- A home volume in the rest of the card (fstab has `LABEL=leandros-home /home`, `nofail`) could be made safely: the file system
  first, flushed and read back, its entry in the partition table last, one sector. But the kernel makes no device for a further
  partition of the card it started from: there are the root (`vdb`), the boot partition (`vdc`) and the whole card
  (`mmcblk0`, read-only outside a write window), see `takes_parts` in `drivers/src/blkdev.rs`. Such a volume could not be
  mounted. The kernel part comes first, and it touches the driver's write protection.

Until then: `LEANDROS_F2FS_SIZE_MIB` at build time makes a larger root (the image then needs a card of that size).

## Identity

- No ssh host key, machine id or DHCPv6 identifier is in the image; sshd, the dbus service and `netctl` make
  them on the first start (`check-image.py` reads the file list of the root for this).
- No Wi-Fi network, no `authorized_keys`: `rpi5-image.sh` stops when a variable that stages such a file is set.
- Accounts: `leandro`/`leandro` and `root`/`root`, the published defaults (the check computes the hashes and
  compares). sshd accepts a password equal to the user name only in an image marked for a virtual machine
  (`leandros.vmimage=1`), and the check refuses that mark in `cmdline.txt`; so over the network these passwords
  open nothing. In the text image a login with the published password asks for a new one before the shell starts
  (`/bin/login`, only where `/etc/leandros/ask-new-password` exists). The desktop's greeter does not ask: `passwd` in a
  terminal changes the password, `sudo passwd root` that of root. The USB image has no password at all: accounts locked.
- Partition identifiers: the disk signature and the FAT volume id are derived from the version and the variant, so they are
  the same on every medium written from one image. The root is found by the signature. The f2fs UUID is the same on every
  medium too and nothing reads it.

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

With `--manifest` it also checks the variant: no graphical program, library or data in the text root and the programs of a
text system there; the desktop in the desktop root; no live mode in an installed system.

## Trying the images on a board

No image of these three has been started on a board yet.

Needed: a Raspberry Pi 5, an SD card of 8 GB or more whose content may be lost, a monitor on HDMI0 and a USB
keyboard; better also a 3.3 V serial adapter on the 3-pin debug connector (115200 8N1) and a network cable.
The board's EEPROM is not changed by any step. Take `sd-text` first: it is small, and it has the same kernel and boot files.

1. Check the download: `sha256sum -c leandros-V-rpi5-sdcard-text.img.xz.sha256`.
2. Write the card. Either Raspberry Pi Imager: device "Raspberry Pi 5", OS "Use custom", pick the `.img.xz`,
   and answer **no** to "apply OS customisation settings" (they are for Raspberry Pi OS). Or, with the card as
   `/dev/sdX` (check with `lsblk`, it is erased):
   `xz -dc leandros-V-rpi5-sdcard-text.img.xz | sudo dd of=/dev/sdX bs=4M conv=fsync status=progress`
3. Connect the monitor **before** power (the display is set up once, at start), the keyboard, the cable, the
   serial adapter. Put the card in. Power on.
4. Serial, first seconds: the firmware names each file it reads. Expected: `config.txt`,
   `bcm2712-rpi-5-b.dtb`, on a D0 board also `overlays/overlay_map.dtb` and `overlays/bcm2712d0.dtbo`,
   `cmdline.txt`, `initrd.cpio`, `kernel.img`, each with a "Read ... bytes" line, and no stop for a missing
   `start4.elf`. Then the kernel's lines, `[pifw] firmware boot: partition=1 tryboot=0`, the root mount and
   `login:`, on the serial port and on the monitor.
5. Log in as `leandro` / `leandro`. Expected: "This password is the published one of the image", a question for a new
   password, then the shell. Type `leandro` as the new one first: it asks again. Log out and in: the new one opens the
   account and nothing asks. The same for `root` / `root`.
6. As root, note the output of:
   - `cat /proc/cmdline` (has `root=PARTUUID=` and eight hex digits, `-02`) and `cat /proc/leandros_sd` (`state=granted`, `own`)
   - `df -h /` (size and free space of the root) and `lsblk`
   - `ls -l /etc/ssh/ssh_host_ed25519_key /etc/machine-id` (both made at this first start)
   - `ip addr` (an address on `eth0` with the cable in), `netctl scan` (networks seen), `aplay -l`
   - `apk update && apk add --simulate htop`
7. Persistence: `echo trial > /root/trial; sync; reboot`. After the restart `cat /root/trial` prints `trial`,
   and the host key and machine id are the ones of step 6.
8. Identity of a second card: write the same image to another card, start it, compare `cat /etc/machine-id`
   and `cat /etc/ssh/ssh_host_ed25519_key.pub` with the first card. Both must differ.
9. The desktop image: steps 1 to 4 with `leandros-V-rpi5-sdcard-desktop.img.xz`. The monitor shows the greeter, then the
   desktop after logging in as `leandro` / `leandro`. There is no "Install LeandrOS" icon on the desktop. `passwd` in a
   terminal asks for the present password and sets a new one.
10. The USB image: write `leandros-V-rpi5-usb-installer.img.xz` to a stick (8 GB or more) as in step 2. First with **no card**
    in the slot: the desktop comes up without a login, with the icon "Install LeandrOS" on it. In a terminal `cat
    /proc/cmdline` has `leandros.live=1`; a file made there is gone after a restart.
11. The stick with the card of step 2 in the slot. The board starts the card (default boot order): its root must be the
    card's (`cat /root/trial` prints `trial`), not the stick's. To start the stick with a card in the slot, put the card in
    after the desktop of the stick is up, or change the boot order.
12. Install: the stick running, a spare card or a second USB disk whose content may be lost. Start "Install LeandrOS", choose
    that disk, give an account and a password. When it is done shut down, **remove the stick**, start: the greeter takes the
    new account, `df -h / /home` shows whether `/home` is its own volume.

Report: board revision and memory (first firmware lines), the bootloader date, each step with pass or the
lines that differ. A step that fails in 4 before the kernel's first line is a matter of the three differences
named under "Layout"; the fastest cross-check is a card from `scripts/prepare-rpi5-sdcard.sh --boot-mode direct`
of the same build.
