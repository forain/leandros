# The installer

LeandrOS installs from a running live system (the USB stick) onto an internal disk. Two pieces do it:

- **`leandros-install`** ([`userland/leandros-install`](../../userland/leandros-install/README.md)): a privileged, headless backend, `/usr/sbin/leandros-install`, std on musl. It plans, writes and verifies. Every command takes `--json` and prints one JSON object per line, which is the contract the GUI reads.
- **The installer GUI** ([`ports/leandros-installer`](../../ports/leandros-installer)): an iced application in the COSMIC session (`com.leandros.Installer.desktop`) that opens maximized and runs the backend through `sudo`. It never touches a disk itself.

The backend's README is the full reference for flags and event fields; this page is the map.

## What an install writes

`leandros-install list [--json]` shows the disks and why each is eligible or not. `install --target /dev/X --yes` then writes, in order, a fresh GPT with random GUIDs and four partitions: an ESP (512 MiB FAT32), the root (a block copy of the live root with zero blocks skipped, then a SHA-256 verify), a 64 MiB log partition at the end, and home (the rest, a freshly seeded `leandros-home` f2fs volume). Every `*.conf` on the ESP gets `root=PARTUUID=<root>`; NVMe targets also get `nvme.rw=1`.

The backend refuses, with no override, a target that is the boot disk, has a mounted partition, is too small (about 19 GiB) or is read-only; removable disks, and every disk on USB, need `--allow-removable`. Without `--yes` nothing is written, and `--dry-run` prints the plan and the rewritten boot configuration only. While the root is copied `/` is remounted read-only. An NVMe disk the installer made writable (`BLKROSET 0`) is set read-only again when the process ends.

The copied root then gets an identity of its own (`src/identity.rs`, step `identity`, with and without setup flags): SSH host keys, the machine id, the DHCPv6 identifier and the Bluetooth bonds are removed and the logs are emptied. The ESP is written last, so an interrupted install does not boot. The first boot makes a new host key, machine id and identifier. Root's `authorized_keys` and the saved Wi-Fi networks stay, and the installer says so.

LeandrOS partitions carry their own type GUIDs and GPT attribute bit 63 (no-auto), so Linux `gpt-auto` never mounts them; the legacy Linux GUIDs of older sticks are still recognised by the kernel's partition scan ([filesystems.md](../servers/filesystems.md#partition-scanning)).

## Account, time zone and keyboard

Any install mode takes the setup flags; without them no account or setting changes and the image's `leandro` account keeps its password:

```
--user NAME  --full-name TEXT  --password-hash-file F | --password-stdin
--timezone ZONE  --keymap LAYOUT[:VARIANT]  --lock-root | --keep-root-password  --autologin
```

[`lib/instsetup`](../../lib/instsetup) validates everything before any disk write (user name, password strength, zone, layout). The password comes from a `$6$` crypt string in a root-owned 0600 file or one plaintext line on stdin, never from argv. After the root copy is verified, the target root is mounted read-write and `passwd`, `group`, `shadow`, `subuid` and `subgid` are rewritten for the renamed user, along with the time zone, the console keymap (`vconsole.conf`), the X11 keyboard configuration and the COSMIC default layout, atomically. Root is locked unless `--keep-root-password`. `--autologin` only adds an `[initial_session]` to `greetd.conf`.

Three more subcommands serve the GUI: `validate-setup` (no root needed), `inspect --target /dev/X` (the account, zone and keymap of an existing LeandrOS root, mounted read-only) and `live-apply` (applies the zone and console keymap to the running live system so the GUI's choices show at once). The GUI's setup steps are the keyboard layout (applied live), the time zone (with offline suggestions), and the account (user name defaulting to `leandro`, full name, a password strength meter, autologin off by default).

## Dual boot

An install can sit next to another OS. The disk needs a valid GPT, one ESP in the systemd-boot layout and 19 GiB of room. An ESP that only Windows boots from is accepted with `--windows` (a check box in the GUI), and a Windows on the disk must be shut down cleanly and not encrypted; see [Next to Windows](../../userland/leandros-install/README.md#next-to-windows).

| Mode | What it does |
|---|---|
| `--mode dualboot --use-free` | adds partitions only in unallocated space; the only existing data written is a backup and three marker-owned files on the shared ESP |
| `shrink` then `--after-shrink` | session A shrinks an ext4 partition (filesystem only, with e2undo files and a rehearsal on a sparse clone), Linux boots once to check it, then session B cuts the GPT entry and installs into the freed gap. `shrink-status` reports `none`, `interrupted`, `boot_linux` or `ready_b` |
| `--reinstall [--keep-home\|--wipe-home]` | rewrites the existing LeandrOS partition set in place; the GPT is untouched and home is kept by default. `--keep-home` refuses a `--user` that differs from the existing account |
| `repair-esp` | recreates the three LeandrOS files on the shared ESP. Shut Windows down with `shutdown /s /t 0` first: a hibernated Windows (Fast Startup counts) has the ESP in its saved state. The command checks this and refuses; `--ignore-windows` writes all the same. It first saves the ESP to `/var/backups/esp` and prints the path |

Every dual-boot run evaluates gates first (`gate` events: boot stick, disk, size, ESP, backup space, AC power, shrink state) and aborts before any write on a failure. Before the first write it backs up the first and last MiB of the disk, the GPT and the whole ESP to the stick, and reads the backup back.

Erasing a whole disk (the default mode) checks one thing about other disks: an ESP that starts a Windows on another disk. The installer names that Windows and stops until it is told `--erase-windows-boot`, at the terminal or with a check box in the GUI.

## Tests

| Test | What it covers |
|---|---|
| `scripts/installer-test.sh <arch> virtio` | the full install into a virtio disk and a boot from it |
| `scripts/dualboot-free-test.sh <arch>`, `scripts/dualboot-reinstall-test.sh` | free-space and reinstall dual boot against a generated fixture disk (`scripts/make-dualboot-fixture.sh`; found without `FX_DIR` through `scripts/lib/fxdir.sh`) `DBREINST_SETUP=1` also covers keep-home with the same user |
| `scripts/dualboot-gui-test.sh`, `ports/leandros-installer/test/guiwalk.py` | the GUI walked through its steps |
| suites `instsetup` (setup end to end on NVMe) and `guiwalk` | opt-in in `runtests` |
| suite `instgui`: `leandros-installer --self-test-setup` | the setup pages' logic and the exact arguments for the backend, without a display; also part of the everyday run |
| suite `rawwrite` | block write throughput floors (virtio and NVMe) and a SHA check; raw block writes are sent as one multi-block request, which took the virtio install test from about two hours to about 96 s |
