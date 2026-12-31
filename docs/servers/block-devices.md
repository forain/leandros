# Block devices

Disks appear to programs as on Linux: nodes in `/dev`, a tree in `/sys`, descriptors with an offset, the usual ioctls, uevents, and loop devices. The node side is [`servers/vfs/src/block.rs`](../../servers/vfs/src/block.rs); the disks themselves are registered by the drivers in [`drivers/src/blkdev.rs`](../../drivers/src/blkdev.rs). This is enough to run `udisks2`, `fstrim`, `losetup`-style tools and the unmodified [disks-rs](../userland/ports.md) partitioner.

## What programs see

| Thing | Details |
|---|---|
| Names | whole disks `vda`, `sda`, `mmcblk0`, `loop0` (a counter per class); partitions `<disk>N`, or `<disk>pN` when the disk name ends in a digit |
| Major numbers | 254 `vd`, 8 `sd`, 259 `nvme`, 179 `mmcblk`, 7 `loop`; for `vd` and `sd` the minor is disk × 16 + partition |
| Node rights | `root:disk 0660`, checked at `open` and `access` |
| `/sys/class/block/<name>/` | `size`, `start` (always in 512-byte sectors), `partition`, `dev`, `removable`, `queue/logical_block_size`, `queue/discard_*`, `discard_alignment`, `device/model`, `loop/backing_file`, `subsystem`, `uevent`. The entries are links into `/sys/devices`, as are `/sys/dev/block/<maj>:<min>` |
| `/proc/partitions`, `/proc/diskstats` | Linux's formats (17 fields); a whole disk includes its partitions; discards are counted |
| uevents | `NETLINK_KOBJECT_UEVENT` with `SUBSYSTEM=block`: `add` for a disk and then its partitions, `remove` in the other order, `change` after a table was read again. Writing an action into `uevent` sends it again |
| `lsblk` | [`userland/lsblk`](../../userland/lsblk) |

Ioctls and calls on a block descriptor:

- `BLKGETSIZE64` and `seek(End)` for the size, `fsync`, `O_DSYNC`/`O_SYNC` writes, `BLKFLSBUF`.
- `BLKRRPART` and `BLKPG` add/delete (in bytes) update the registry, so a partition made at run time can be mounted by name, `LABEL=` and `PARTUUID=`. They are `EBUSY` while a partition is open or mounted and need `CAP_SYS_ADMIN`.
- `BLKDISCARD`: see [Discard](#discard).
- `O_EXCL` without `O_CREAT` gives the opener the device to itself among those that ask for it: a second such open, such an open of a mounted device, and a mount of a device opened that way are `EBUSY`. A partition conflicts with its whole disk, not with other partitions.
- `CDROMEJECT`, `CDROMCLOSETRAY` and `SG_IO` (START STOP UNIT and SYNCHRONIZE CACHE only) on a USB disk opened for writing; `EBUSY` with a mounted file system.
- A raw write goes to the device as one request for head, body and tail. Raw writes under a mounted file system are refused.

Each descriptor has its own offset, and copies of it (`dup`, `fork`) share that offset.

## Loop devices

`/dev/loop0` to `loop7` exist from boot; `/dev/loop-control` (`LOOP_CTL_GET_FREE`, `LOOP_CTL_ADD`, `LOOP_CTL_REMOVE`) makes up to 256. Supported: `LOOP_SET_FD`, `LOOP_CONFIGURE`, `LOOP_CHANGE_FD`, `LOOP_SET_STATUS64` (offset, size limit, autoclear, partscan), `LOOP_GET_STATUS64`, `LOOP_SET_CAPACITY`, `LOOP_CLR_FD`.

- A device holds the **open file** it was given, never a path: the file can be renamed or unlinked. It must be a regular file open for reading; the device is read-only when the file or the device was not opened for writing.
- `LOOP_CLR_FD` waits for the requests under way and, like an unmount, for the last user. `LOOP_CTL_REMOVE` is `EBUSY` while the device is bound, open or mounted.
- `fsync` of the device is an fsync of its file; a discard punches a hole in the file.
- **Mounting.** `mount -o loop[=/dev/loopN][,offset=N][,sizelimit=N] file dir` binds the file with autoclear and mounts it; it reuses a device that already shows the same part of the file and refuses one that overlaps. A mounted loop device (or a partition of it) is a disk of class `loop` of its own ([`kernel/src/loopdisk.rs`](../../kernel/src/loopdisk.rs)) with a kernel thread for its requests, so file systems stacked through loop devices do not deepen the stack. Shutdown ends such mounts first, newest first. f2fs in a file on f2fs works (suite `f2fsnest`).

## Partition scanning

[`drivers/src/partscan.rs`](../../drivers/src/partscan.rs) is a parser over a read callback:

- **MBR**: primary entries only; a FAT boot sector without a table is not taken for one; extended containers are skipped.
- **GPT**: found through the protective `0xEE` entry; header and entry-array checksums are verified, with a fallback to the backup header.
- **Optical discs** (2048-byte sectors): only a GPT counts, in the 512-byte units a hybrid ISO is written with. The partitions are `sr0p1`, `sr0p2`, …; an MBR alone gives none.
- `PARTUUID` in both text forms (GPT, and MBR `ssssssss-pp`).

Registrations are serialised, so a disk's partitions follow it directly even when two disks appear at once.

## The two registries

- **`drivers::blkdev`**: 128 slots of physical disks and scanned partitions. A slot is reused after an unplug, but an index is not (index = slot + generation × 128), so whatever still holds an old index never reaches the new disk.
- **The VFS registry** (`BDEVS`, 512 slots) mirrors it on demand and adds loop devices and `BLKPG` partitions. It reaches the drivers through a `DiskOps` table registered at boot; without one every block call answers `ENXIO`.

Neither registry lock is held across I/O: loop I/O re-enters the VFS on the same thread.

## Unplug and removable disks

When a USB stick is pulled, its entries are marked gone: requests fail with `EIO`, the nodes disappear, and a file system on it can still be unmounted. Writing to the `remove` file of a USB device in `/sys` flushes its disks and detaches it; that is how `udisks2` switches a stick off.

Sticks and camera cards reach the desktop as on Linux: uevent → `udevd` (eudev, [`ports/udev`](../../ports/udev/README.md)) → `udisks2` → the gvfs volume monitor → cosmic-files. A click mounts the volume below `/run/media/<user>` with `nosuid,nodev`. Only vfat, exfat and ext4 are mounted this way, read-only unless `fat.rw=1` or `ext4.rw=1` is set; a user of the active local session may mount and eject removable disks only. Nothing is mounted by itself. With `udev=0` sticks are not shown on the desktop; `mount` by hand still works.

## Discard

| Path | State |
|---|---|
| `BLKDISCARD` | NVMe (deallocate), virtio-blk, loop (a hole in the file); refused like a write (read-only `EPERM`, mounted `EBUSY`). Whole units of the disk's granularity, inside the range |
| USB disks | only with `usb-storage.discard=1` and when the device reports UNMAP with limits |
| Pi SD card (built-in driver) | only with `sdhci.discard=1`, only inside the root file system; never run on a real card |
| `FITRIM` (`fstrim`) | f2fs only: a checkpoint, then every block that is free now and in that checkpoint is discarded, in batches, without I/O under the volume lock. Root only |
| mount option `discard` | f2fs only, off by default: the thread `f2fs-discard` sends the blocks each checkpoint freed, once a second, in runs of 64 KiB or more. On a disk without discard the option stays off |

Not there: `BLKZEROOUT`, `BLKSECDISCARD`, discard with the loadable SD driver, discard from a mounted loop device, `FITRIM` on other file systems. A failed discard keeps its blocks out of use until the next boot.

## /dev/root and booting from USB

`mount("/dev/root")` is resolved by the kernel, in this order:

1. `root=/dev/<name>` or `root=PARTUUID=…` on the kernel command line. A value that matches nothing, or of an unknown form (`UUID=`), is `ENODEV`; a `PARTUUID` on two partitions is `ENOTUNIQ`. The kernel does not guess.
2. Disk index 1 when it is a whole `vd` disk with an f2fs superblock (the QEMU layout: `vda` boot, `vdb` root, `vdc` home).
3. The only removable or `sd*` disk or partition with f2fs that is not the home volume (label `leandros-home`); ties are broken by the boot disk, then by partition type. Two candidates are `ENOTUNIQ`.

`init` waits `rootwait=<seconds>` (default 30) for the root, because a USB stick appears late, and logs `[BLK] /dev/root -> <name>`. With `root=` given it never falls back to `/dev/vdb`. `root.fail=reboot` restarts the machine instead of stopping; use it only on trial boot entries.

`mount` resolves `LABEL=<f2fs label>` and `PARTUUID=` sources itself; a label on several volumes picks the one on the root's disk, then the boot disk. A stick written by [`scripts/write-usb.sh`](../../scripts/write-usb.sh) carries `root=PARTUUID=`; `run-qemu.sh <arch> --usb-stick[=gpt]` boots one in QEMU.

The USB mass-storage driver ([`drivers/usb/src/msc`](../../drivers/usb/src/msc)) speaks Bulk-Only Transport with READ/WRITE(10) and (16), `SYNCHRONIZE CACHE` for a flush (a device that refuses it is treated as write-through), FUA when the device offers it (`usb-storage.fua=0` turns it off), and an error ladder of three attempts, reset, three attempts. Hardware notes are in [../hardware/pc.md](../hardware/pc.md).

## Raspberry Pi SD card

The Pi 5's built-in SD driver ([`drivers/src/sdhci.rs`](../../drivers/src/sdhci.rs)) never writes a card that is not LeandrOS's own.

- Only an f2fs volume labelled `leandros-root` unlocks writes. A foreign card stays locked and is never picked as root; the grant is dropped when the card changes.
- `/dev/mmcblk0` and its partitions are read-only unless a live `BLKWRWIN` window (root, used by the installer) covers the write. Raw writes over the mounted root are `EBUSY`.
- `/proc/leandros_sd` shows the card, the grant range, the writes issued and refused, and the write policy of every node.
- The driver runs SDR104 at 1.8 V (`sdhci.uhs=0` opts out), multi-block transfers (`sdhci.multi=0`) and ADMA2.
- `mbrtool` (a mode of [`espctl`](../../userland/espctl/src/main.rs)) edits the partition table.

See [../hardware/raspberry-pi-5.md](../hardware/raspberry-pi-5.md).

## Formatting

Alpine's `dosfstools`, `xfsprogs` and `e2fsprogs` provide `mkfs.fat`, `mkfs.xfs` and `mkfs.ext4`. There is no `mkfs.f2fs` in the image ([F2FS](f2fs.md#using-it)).

## Kernel command-line knobs

| Knob | Default | Meaning |
|---|---|---|
| `root=`, `rootwait=N`, `root.fail=reboot` | none, 30, off | see above |
| `blk.rw=` | none | a list of `PARTUUID`s (or `disk:` entries) that may be written |
| `usb-storage.fua=0` | on | no FUA writes |
| `usb-storage.discard=1`, `sdhci.discard=1` | off | discard on USB disks / the Pi SD card |
| `usbms.wryield=0` | on | one FIFO queue instead of reads first ([pc.md](../hardware/pc.md#reads-before-writes-and-the-slow-stick-emulation)) |
| `usbms.delay_us=N`, `usbms.wdelay_us=N` | 0 | slow-stick emulation: add N µs to every read / write command |
| `udev=0` | on | do not start `udevd` |

## Code and tests

- [`servers/vfs/src/block.rs`](../../servers/vfs/src/block.rs), [`drivers/src/blkdev.rs`](../../drivers/src/blkdev.rs), [`drivers/src/partscan.rs`](../../drivers/src/partscan.rs), [`drivers/src/discard.rs`](../../drivers/src/discard.rs), [`drivers/src/virtio_blk.rs`](../../drivers/src/virtio_blk.rs), [`drivers/src/usb_storage.rs`](../../drivers/src/usb_storage.rs), [`servers/sysfs/src/devtree.rs`](../../servers/sysfs/src/devtree.rs).
- Host tests: `drivers/partscan-tests`, `drivers/usb/msc-tests`, `drivers/flush-tests`.
- Suites: `blkevent`, `blkflush`, `blkfua`, `blkpgreg`, `udisks`, `sdcard`, `f2fsnest`; `ktest=blkreuse`; `usbunplugtest.py <arch> many`; `disktester` (run in `/root/disks-rs`) partitions and formats a loop device end to end.
