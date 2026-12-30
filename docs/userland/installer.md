# The installer

LeandrOS installs from a running live system (the USB stick) onto an internal disk: the
whole disk, or next to a Linux or a Windows that is already there. Two programs do it:

- **`leandros-install`** ([`userland/leandros-install`](../../userland/leandros-install/README.md)),
  `/usr/sbin/leandros-install`: the backend, run as root. It plans, writes and verifies.
  With `--json` it prints one JSON object per line, which is what the GUI reads.
- **The installer GUI** ([`ports/leandros-installer`](../../ports/leandros-installer)): an
  iced application in the COSMIC session (`com.leandros.Installer.desktop`). It runs the
  backend through `sudo` and never touches a disk itself.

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
  mounts them by itself ([../servers/filesystems.md](../servers/filesystems.md#partition-scanning)).
- **Secure Boot must be off** (gate `SB`, in every mode). A computer with Secure Boot on
  does not start the LeandrOS stick either.

## Account, time zone and keyboard

Every install mode takes the setup flags. Without them nothing changes and the image's
`leandro` account keeps its password.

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
- An ESP with only Windows' boot manager is accepted with `--windows` (a check box in the
  GUI). No boot menu entry is written, Windows stays the default, and the run ends with
  the `bcdedit` commands that add a firmware entry from Windows.
- `repair-esp` runs the same check; `--ignore-windows` skips it for a Windows that is gone.

Installing next to a real Windows disk has not been tried yet; do a `--dry-run` first.

## Tests

| Test | What it covers |
|---|---|
| `scripts/installer-test.sh <arch> virtio` | a full install into a virtio disk and a boot from it |
| `scripts/dualboot-free-test.sh`, `dualboot-reinstall-test.sh` (suite `dbreinstall`) | free-space and reinstall dual boot on a generated disk (`scripts/make-dualboot-fixture.sh`) |
| `scripts/dualboot-shrink-test.sh`, `dualboot-sessb-test.sh`, `dualboot-esp-test.sh` | the ext4 shrink, the install after it, the shared ESP |
| `scripts/dualboot-windows-test.sh` (suite `dbwindows`) | an install next to a made-up Windows disk |
| `scripts/dualboot-gui-test.sh`, suite `guiwalk` | the GUI walked through its steps |
| suite `instsetup` | account, zone and keymap end to end on NVMe |
| suite `rawwrite` | floors for the write rate to a raw disk (virtio and NVMe) and a SHA check |

All of these are opt-in in `runtests`.
