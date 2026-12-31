# devtmpfs: /dev on memfs, devices by number

`/dev` is an ordinary [memfs](../servers/fscore.md) mount whose device nodes the kernel makes and removes, and a device is reached by its number from a node on **any** file system. This page records the design; what programs see is in [VFS](../servers/vfs.md#devices-and-the-console). The model is Linux's `drivers/base/devtmpfs.c` and `fs/char_dev.c`.

## Why

`/dev` used to be a table of paths inside the VFS. A `chmod` there did not last, a node made with `mknod` on another file system (a container's `/dev`, a chroot) did not reach its driver, and the table had 32 places. Making `/dev` a real file system and opening by number removes all three: permissions are the node's own inode, every node of a number opens the same driver, and the tables grow.

## The device table

[`servers/vfs/src/cdev.rs`](../../servers/vfs/src/cdev.rs) keeps one growable map from (major, minor) to an entry:

| Entry | Meaning |
|---|---|
| built-in | `mem`, `null`, `zero`, `full`, `random`, `urandom`, `watchdog`, `tty`, `console`, `ptmx`, `tty0..6`, `fb0`, `loop-control` |
| port | a device a server or driver registered (DRM, evdev, PipeWire, FUSE, KVM, ...) |
| pending | a number a module declared with a `devnode` alias; the driver is not loaded yet |

- **`dev_open` is the one way in.** It checks the device cgroup by number, finds block devices in the block registry and character devices in the table, and for a pending or unknown number asks the module loader once and retries, then answers `ENXIO`.
- **No permission check inside.** The file system that owns the node has already checked the node's mode, ACL and the mount's `nodev`.
- A registration with number 0:0 gets a dynamic major from 234 to 254. Registering a number again replaces the entry; unregistering a module's device puts the pending entry back, so the next open loads the module again.
- pty slaves (majors 136 to 143) are served by devpts, not by the table.
- Loop partitions have minor `0x400 + loop × 16 + partition`, so that no partition shares a number with another loop device.

## The memfs instance (S2)

memfs has two functions for the kernel, `dev_mknod` and `dev_remove`, and marks the inodes they make.

- **`settle()`** ([`devtmpfs.rs`](../../servers/vfs/src/devtmpfs.rs)) compares the device tables with the nodes it made and creates or removes the difference. It is idempotent and keeps no queue. It runs when a device registers or unregisters, and before a `/dev` lookup when the block registry changed. Block and loop ioctls settle before they return, so the node is there when the call is.
- **Removal follows Linux.** Only a kernel-made inode of the same kind and number is removed, then empty kernel-made parent directories. A node the user made, renamed or replaced stays; a `chmod` does not protect a node.
- **Fixed entries**: `pts` (0755), `shm` and `mqueue` (1777), and the symlinks `fd`, `stdin`, `stdout`, `stderr` (to `/proc/self/fd/N`) and `core`. `pts`, `shm` and `mqueue` stay served by the VFS.
- `/dev/dri`, `/dev/input` and `/dev/net` exist only while a node needs them.
- inotify reports kernel-made nodes (`IN_CREATE`, `IN_DELETE`).
- A failing setup of `/dev` panics at boot instead of leaving half a `/dev`.

## Identity of an open device

The open answers the device number together with the node's inode and generation, and the open file description keeps them. So `fstat` reports the node that was opened (mode, owner, times), also for a copy made with `mknod`, and a renamed node's descriptor follows it. An unlinked node reads as `<path> (deleted)`. Not covered: nodes in the built-in tmpfs pool, pty ends, and `/dev/tty`, which reports the terminal it stands for.

## Default node modes

They follow udev: `/dev/console` root 0600, `/dev/tty0..6` root:tty 0620, media controller nodes root:video 0660. `/dev/input/hotplug` stays 0666: it is a read-only event stream for processes outside the `input` group.

## Decisions and deviations

- **`/dev` is not mounted `nosuid`.** bubblewrap binds `/dev/null` inside a new user namespace and then remounts without `nosuid`; with a locked `nosuid` on the copy that remount is `EPERM`, on Linux as well.
- **`stat("/dev/tty")` answers for the caller's terminal**, not for the 5:0 node, because programs compare it with their terminal's number.
- **Speed.** An open of `/dev/null` goes straight to the `/dev` mount through a per-CPU pointer and skips the general open path; other nodes take the normal walk. `/bin/cdevtest bench` measures open and stat of device nodes.

## Tests

`cdevtest` (suite `cdev`; `cdev.selftest=1` adds a hook that registers test devices): `mknod` copies of the common numbers on tmpfs and f2fs open the same driver as the `/dev` name, an unserved number is `ENXIO`, more than 32 devices register, `chmod` persists, hot-plugged nodes appear before the call returns, kernel-made nodes are removed and user-made ones kept, descriptors keep their node's identity (`dev_fd_identity`, `dev_fd_copy`, `dev_fd_rename`), default modes (`dev_default_modes`). The device cgroup by number is tested by `bpftest`.
