# The installer

LeandrOS installs from a running live system onto an internal disk: the whole disk, or next
to a Linux or a Windows that is already there. The live system is a
[release image](../development/releases.md) (a USB stick, or for the PC also a disc) or a
developer's stick. Two programs do it:

- **`leandros-install`** ([`userland/leandros-install`](../../userland/leandros-install/README.md)),
  `/usr/sbin/leandros-install`: the backend, run as root. It plans, writes and verifies.
  With `--json` it prints one JSON object per line, which is what the GUI reads.
- **The installer GUI** ([`ports/leandros-installer`](../../ports/leandros-installer)): an
  iced application in the COSMIC session (`com.leandros.Installer.desktop`). It runs the
  backend through `sudo` and never touches a disk itself. In the live session of a release
  image the icon "Install LeandrOS" on the desktop opens it.

The backend's README is the reference for every flag, gate and event; this page is the
map.

## Commands

| Command | What it does |
|---|---|
| `list [--json]` | the disks, and why each is eligible or not |
| `install --target /dev/X --yes` | erases the disk and installs |
| `install --mode dualboot --target /dev/X --use-free --yes` | installs into free space ([Dual boot](#dual-boot)) |
| `shrink`, `shrink-status`, `install --mode dualboot --after-shrink` | make room in a Linux ext4 partition, then install into it |
| `install --mode dualboot --reinstall` | writes the existing LeandrOS partitions again |
| `repair-esp` | writes the LeandrOS files on a shared ESP again |
| `check-windows --target /dev/X` | says what the installer sees of a Windows on the disk |
| `validate-setup`, `inspect --target /dev/X`, `live-apply` | for the GUI: check the setup values (no root needed); read account, zone and keymap of an installed LeandrOS; apply zone and keymap to the live system |

Without `--yes` nothing is written. `--dry-run` evaluates every check and prints the plan
and the boot configuration it would write.

## What an install writes

A fresh GPT with random GUIDs and four partitions, in this order:

| Partition | Content |
|---|---|
| ESP, 512 MiB FAT32 | the boot loader and kernel. Every `*.conf` gets `root=PARTUUID=<root>`; NVMe targets also get `nvme.rw=1` |
| root | a block copy of the live root, zero blocks skipped, then a SHA-256 verify |
| log, 64 MiB at the end | the kernel log partition |
| home, the rest | a new `leandros-home` f2fs volume |

- The backend refuses, with no override, a target that is the boot disk, has a mounted
  partition, is smaller than about 19 GiB or is read-only. Removable disks and every disk
  on USB need `--allow-removable`.
- Before a disk is erased one line says what is on it. When its ESP starts a Windows that
  is on another disk, or the installer cannot tell (an MBR disk, NTFS or BitLocker without
  a partition table), it stops until it is told `--erase-windows-boot` (a question at the
  terminal, a check box in the GUI).
- While the root is copied `/` is read-only. An NVMe disk that the installer made writable
  is read-only again when the process ends.
- The copied root gets an identity of its own (`src/identity.rs`): SSH host keys, the
  machine id, the DHCPv6 identifier and the Bluetooth bonds are removed and the logs
  emptied; the first boot makes new ones. Root's `authorized_keys` and the saved Wi-Fi
  networks stay, and the installer says so.
- The ESP is written last, so an interrupted install does not boot.
- LeandrOS partitions have their own type GUIDs and GPT attribute bit 63, so Linux never
  mounts them by itself ([partition scanning](../servers/block-devices.md#partition-scanning)).
- **Secure Boot must be off** (gate `SB`, in every mode). A computer with Secure Boot on
  does not start the LeandrOS stick either.

## Account, time zone and keyboard

Every install mode takes the setup flags. Without them nothing changes and the image's
`leandro` account keeps its password. A release image has no account with a password: an
install from it needs `--user` with a password and is refused without, and root stays locked.

```
--user NAME  --full-name TEXT  --password-hash-file F | --password-stdin
--timezone ZONE  --keymap LAYOUT[:VARIANT]  --lock-root | --keep-root-password  --autologin
```

[`lib/instsetup`](../../lib/instsetup) checks everything before any disk write (user name,
password strength, zone, layout). The password comes from a `$6$` crypt string in a
root-owned 0600 file or from one line on stdin, never from the command line. After the
root copy is verified, `passwd`, `group`, `shadow`, `subuid` and `subgid` are rewritten
for the renamed user, with the time zone, the console keymap (`vconsole.conf`), the X11
keyboard and the COSMIC layout. Root is locked unless `--keep-root-password`.
`--autologin` adds an `[initial_session]` to `greetd.conf`
([../desktop/login.md](../desktop/login.md#using-it)).

The GUI's steps are the keyboard layout (applied at once), the time zone, and the account
(user name `leandro` by default, full name, a password strength meter, autologin off by
default).

## Dual boot

The disk needs a valid GPT, one ESP in the systemd-boot layout and 19 GiB of room. Every
dual-boot run evaluates its gates first (`gate` events: boot stick, disk, size, ESP,
backup space, AC power, shrink state, Windows, Secure Boot) and stops before any write
when one fails. Before the first write it copies the first and last MiB of the disk, the
GPT and the whole ESP to the stick and reads the copy back.

| Mode | What it does |
|---|---|
| `--mode dualboot --use-free` | adds partitions only in unallocated space; of the existing data it writes only three files of its own on the shared ESP |
| `shrink`, then `--after-shrink` | first session: shrinks an ext4 file system (with undo files and a rehearsal on a sparse copy). Linux then boots once to check it. Second session: cuts the partition and installs into the gap. `shrink-status` reports `none`, `interrupted`, `boot_linux` or `ready_b` |
| `--reinstall [--keep-home\|--wipe-home]` | writes the existing LeandrOS partitions again; the GPT is untouched and home is kept by default. `--keep-home` refuses a `--user` that differs from the existing account |
| `repair-esp` | writes the three LeandrOS files on the shared ESP again, after saving the ESP to `/var/backups/esp` |

### Next to Windows

LeandrOS never writes an NTFS volume, a file of Windows or a firmware variable, and it
never makes a Windows volume smaller: make the free space in Windows (Disk Management,
"Shrink Volume"), then install with `--use-free`. When only the space is missing, `list`
and the size gate say which Windows volume has it and how much to enter there.

- Gate `W1` refuses when a Windows partition is hibernated (Fast Startup, the default
  "Shut down", counts), dirty, encrypted with BitLocker, part of a dynamic disk or of
  Storage Spaces, or cannot be read. Shut Windows down with `shutdown /s /t 0` first. The
  gate names every Windows it looked at, also on other disks when the ESP starts one.
- Gate `H1` refuses when a swap partition of the disk holds the image of a hibernated Linux. A
  swap file and swap inside LVM or LUKS are not seen.
- An ESP with only Windows' boot manager is accepted with `--windows` (a check box in the
  GUI). No boot menu entry is written, Windows stays the default, and the run ends with
  the `bcdedit` commands that add a firmware entry from Windows.
- `repair-esp` runs the same check; `--ignore-windows` skips it for a Windows that is gone.

Installing next to a real Windows disk has not been tried yet; do a `--dry-run` first.

## Raspberry Pi 5

The same two programs install from the Pi 5 USB image to an SD card or to another USB disk. The
backend knows the board by the medium the system started from (`src/rpi.rs`: an MBR and a FAT
partition with `config.txt`, `cmdline.txt` and a `bcm2712*.dtb`). Only a whole disk can be taken: no
dual boot, no reinstall, no shrinking, and no NVMe disk. It has not been tried on a real board yet.

| Partition | Type | Content |
|---|---|---|
| 1 | `0x0c`, 512 MiB | FAT32 `RPI5BOOT`: the stick's boot files, with `cmdline.txt` rewritten |
| 2 | `0x83` | the root, a block copy with a SHA-256 check |
| 4 | `0x83`, the rest | `leandros-home` |
| 3 | `0xda`, 64 MiB at the end | the kernel log partition |

- **MBR, not GPT**, because whether a Pi 5 starts from GPT depends on its EEPROM version. An MBR names
  at most 2 TiB; the rest of a larger disk stays unused.
- **Identity.** Each installation gets a random disk signature, and `cmdline.txt` names the root by it. If
  two attached disks carry the identity of the running root (a copied stick), every target is refused
  until one is unplugged.
- **An SD card** of another system is [locked by the driver](../hardware/raspberry-pi-5.md#sd-write-lock).
  The installer opens the chosen card after all checks and locks it at the end. The card must be in the
  slot when the board starts.
- The boot partition is written last, so an interrupted install does not start.
- The boot order in the EEPROM is never changed. By default the board starts a card before a USB disk:
  remove the stick at the end, and after an install to a USB disk the card too.

## The live image

`scripts/release/pc-iso.sh --version V --out DIR` builds the PC image: one file that starts from a USB
stick or as a disc, by UEFI or BIOS. Its header lists the options.

| Part | Content |
|---|---|
| ISO 9660 with El Torito | Limine, kernel and initrd; `boot/efi.img` is an ESP with the same files |
| GPT in the ISO's system area | p1 that ESP, p2 the f2fs root, p3 1 MiB for Limine's BIOS stage |

- **The medium is never written.** The command line has `root=PARTUUID=<p2> leandros.live=1`: `init`
  mounts the root read-only and puts an overlay in memory above it. Changes are gone after a restart.
- **The live session** is set up by `/usr/lib/leandros/live-setup`, in memory only: `leandro` logs in
  without a password, `sudo` asks for none, COSMIC starts without a login screen. The installer copies
  the volume below the overlay, so an installed system has none of it. The Pi 5 USB image does the same.
- **Content.** `scripts/release/iso/trim.txt` lists what stays out (test programs, game data, NVIDIA
  firmware). `check-content.py` stops the build for host keys, a machine id, saved networks, passwords,
  build paths, or a non-free file that `THIRD-PARTY-pc.md` does not list.
- **The same input gives the same image**: times come from `SOURCE_DATE_EPOCH`, GUIDs from the content.

## Tests

| Test | What it covers |
|---|---|
| `scripts/installer-test.sh <arch> virtio` | a full install into a virtio disk and a boot from it |
| `scripts/dualboot-free-test.sh`, `dualboot-reinstall-test.sh` (suite `dbreinstall`) | free-space and reinstall dual boot on a generated disk (`scripts/make-dualboot-fixture.sh`) |
| `scripts/dualboot-shrink-test.sh`, `dualboot-sessb-test.sh`, `dualboot-esp-test.sh` | the ext4 shrink, the install after it, the shared ESP |
| `scripts/dualboot-windows-test.sh` (suite `dbwindows`) | an install next to a made-up Windows disk |
| `scripts/dualboot-gui-test.sh`, suite `guiwalk` | the GUI walked through its steps |
| suite `ahciinst` | an install onto a SATA disk and a boot from it. On aarch64 the boot loader starts from a copy of the ESP on a virtio disk, because the virtual machine's ARM firmware has no SATA driver |
| suite `piinstall` (aarch64) | a stick laid out for the Pi 5: refusals, a full install to a USB disk, and a start of the new root alone and beside the stick. The board's firmware is not part of it |
| `leandros-installer --self-test-setup` (suite `instgui`) | the GUI's setup steps, also with a made-up Raspberry Pi; needs no display |
| `scripts/release/iso/iso-test.py` | the PC image itself ([testing](../development/testing.md#release-images)) |
| suite `instsetup` | account, zone and keymap end to end on NVMe |
| suite `rawwrite` | floors for the write rate to a raw disk (virtio and NVMe) and a SHA check |

All of these are opt-in in `runtests`, except `instgui`, which is part of the everyday run.
