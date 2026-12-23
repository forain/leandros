# udev

`udevd` is Alpine's eudev package. Here is what the image adds to it (packed by `scripts/mkfs-f2fs-populated.py`):

- `rules.d/` goes to `/etc/udev/rules.d` and replaces the package's rules of the same name. The kernel makes the nodes in `/dev`
  with their final owner and mode and says so in each uevent (`DEVMODE`, `DEVGID`), and it loads its own modules.
- `udev-env` starts a program with the real `libudev.so.1` in `/usr/lib/eudev` (`ports/alpine/private.list`). The one in `/usr/lib`
  is the shim of `ports/input-stack`: it knows input devices only and works without udevd.
- `udisks2/mount_options.conf` goes to `/etc/udisks2`: udisks2 mounts vfat, exfat and ext4 only, always with `nosuid,nodev`.
- `system-services/`, `services/` go to `/usr/local/share/dbus-1`, which both buses read before `/usr/share`: udisks2 and the gvfs
  volume monitors start through `udev-env`.

The disk the system runs from belongs to the system, also when it is a USB stick or a card: `userland/svc/service/udevd/run` writes
`/run/udev/rules.d/75-system-disk.rules`, which sets `UDISKS_SYSTEM` for it and its partitions, so that no user mounts its EFI partition.

The service is `userland/svc/service/udevd`. Boot option `udev=0` turns it off; nothing else in the system waits for it.
