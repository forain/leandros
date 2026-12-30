# fscore design: synthetic trees (`synth`) and sysfs

`fscore::synth` ([`servers/fscore/src/synth.rs`](../../servers/fscore/src/synth.rs)) is the shared base of file systems whose content is generated and not stored, like Linux's kernfs. `/sys` ([`servers/sysfs`](../../servers/sysfs)) and `/proc` ([`servers/procfs`](../../servers/procfs)) are built on it; nothing specific to either is in `synth`. Both are ordinary [`Serve`](fscore-serve.md) mounts, so permissions, symlink walking, `st_dev`, mountinfo, `mount -t sysfs` in a namespace and file handles use the generic paths.

This page records the design of `synth` and of sysfs. `/proc` has [its own record](fscore-procfs.md); the overview is [fscore](../servers/fscore.md). Related: [page cache](fscore-filemap.md), [mount API](fscore-mount.md), [memfs](fscore-memfs.md).

## Why

`/sys` used to be answered by path intercepts in the VFS (branches for open, stat, getdents, readlink, statfs and handles) plus files staged on the disk image by `scripts/mkfs-f2fs-populated.py`. Every new node meant a branch in each call, and stat, fstat and the listing could disagree. A tree of nodes declared in tables gives one answer for all calls. The intercepts and the staged files are gone; only the `/sys` mount point is on the image.

## Nodes

| Kind | Content |
|---|---|
| `Dir(Option<DirProvider>)` | a directory; with a provider its dynamic children follow the static ones |
| `Attr`, `AttrCx`, `AttrTok`, `AttrBy` | an attribute file with `show` and optional `store`. `AttrCx` shows per caller, `AttrTok` gets the token its gate returned at open, `AttrBy` stores with the rights of whoever opened it |
| `Seq` | a read-only file made piece by piece while it is read |
| `Pages` | a read-only file whose snapshot is kept in page-sized pieces |
| `Link(Fixed, Dyn, DynCx, Try)` | a symlink; `DynCx` sees the reader, `Try` may refuse the reader |
| `Bin(bytes)` | fixed bytes with their exact length |

A `Spec` adds permission bits, owner and an optional gate. `chmod` and `chown` are stored per node (udev rules use them).

- **Static tree**: `Synth::add`, `add_path`, `remove`, `remove_path`, `set_provider`, `notify`. Inode numbers come from a counter and are never used again. Children are a name map plus an insertion-order map, so a lookup is O(log n) and the readdir cookie is the creation sequence, stable across removals.
- **Readdir** lists the static children first (cookie below 2^40), then the provider's.

## Providers

A `DirProvider` gives the children that a registry owns (input devices, block devices, processes). `lookup(name)` and `entry(idx)` are enough; the rest are optional and exist because a registry knows things the tree cannot:

| Method | Why it exists |
|---|---|
| `token(name)` | identity of a live child: a changed value means it was removed and added again, so it gets a new generation |
| `ino_of(name)` | keeps an inode number that is already visible elsewhere, so `stat`, `fstat` and `d_ino` agree |
| `entry_from`, `entries_from`, `dir_ents` | a cursor by key and batched listing: a member that exits between two `getdents` calls neither repeats nor skips an entry, and facts per member are computed once per batch |
| `numbers` | children named by numbers (descriptors): a listing asks for the numbers only |
| `listing_key` | a complete listing is cached with the node and replayed while the key is unchanged |
| `alive`, `fresh` | cheap revalidation of a child without building its `Spec` again |
| `per_caller` | the names depend on the caller: "no such name" is not remembered |
| `key(name)` | the same name is another object for another caller (a link of the caller's network namespace, a pid of its pid namespace): each object has its own node and inode number |
| `outlived` | open files of the directory go on when it is gone |

- A provider child is interned by (directory, key), so its inode number is stable while it exists. It is revalidated on getattr, open, readlink and iget; `ESTALE` once the provider no longer has the name.
- Entries from a provider live one second in the caches of `Serve` (static nodes for ever), negative lookups one second.
- **Stamps.** A provider directory can be revalidated without a lock. The tree keeps a `Stamp` per such node and `Synth::set_memo_key` supplies one number that moves whenever anything outside the tree moves that `fresh` depends on. The key is read before the check, so a change during the check can only make the stamp look stale, never current. Stamps are never freed, so a reader's pointer cannot dangle.

## Reads and writes

- **A read never tears.** `show` runs when a handle first reads; later offsets are cut from that handle's snapshot, so a value that changes between two `read(2)` calls is not mixed. Reads go by handle (`FsFeatures::HANDLE_READ`): chunked reads of one descriptor cut one snapshot and do not make the text again per 4 KiB. Open files are never page-cached. Attributes report size 4096 as on Linux.
- **Text that grows with the system must not be one kernel block**, because a large block fails on fragmented memory. `Kind::Seq` makes it while it is read, like `seq_file`: `next(cursor, piece)` appends the next whole records, about a page, and moves a cursor that the producer defines. A small read, a `pread` or an `lseek` is served from the kept piece or by making the text again up to the offset. A list that changes during the read goes on at the next record. `Kind::Pages` is for a table that must come from one moment (mounts). Both can fail with `ENOMEM`, or with a short read when data was already copied.
- **Writes**: `store(data, cx)` only on attributes that have one; an open for writing is `EACCES` otherwise. A write longer than 4096 bytes is cut to 4096. `setattr` of the size is ignored so that `echo > attr` works. create, link, unlink and rename are `EPERM`.
- **Gates.** `Spec::gated(Gate)` with `Access = Open(flags) | Search | Readlink | Follow`. `open` runs the gate once and keeps the returned token in the handle, so the right is decided at open as on Linux and a later read cannot be made with other credentials. `Serve` asks the gate on every walk through a gated directory, also on cache hits, and what lies behind a gate is not remembered. A read without a handle (a page fault, exec) of a gated node is `EACCES`.
- **Poll.** `notify(ino)` bumps the node's version and wakes the waiters; a handle that has read an older version polls `POLLPRI|POLLERR` (`sysfs_notify`), and a read at offset 0 arms it again. Every other mounted file keeps the static always-ready answer. Test attribute: `/sys/kernel/notify_test`.
- **Copying** to and from the caller goes through two function pointers (`Synth::with_copy`): the kernel passes its fault-safe copy, host tests use memcpy.

## sysfs

`sysfs_server::mount` registers the tree at `/sys` at boot (`kernel/src/init.rs`). `/sys/fs/cgroup` stays a separate cgroup2 mount.

| Source | What it builds |
|---|---|
| `tree.rs` | the static part: `bus`, `class`, `dev`, the DRM device with its PCI identity, real symlinks such as `class/drm/<node>` and `dev/char/226:N`, `/sys/block` |
| `legacy.rs` | one adapter from the hook-based synthesisers that stay in `servers/vfs` (block, power supply, backlight, rtc, leds, input, DRM connectors, V4L2, ACPI tables) to providers |
| `devtree.rs`, `usb.rs`, `mmc.rs` | disks and USB devices below `/sys/devices`, `/sys/bus/usb/devices`, the SD card and its host |
| `cpu.rs` | `devices/system/cpu` with topology and caches, `devices/system/node` |
| `net.rs` | `/sys/class/net` for the network namespace of the reader |
| `thermal.rs`, `powercap.rs`, `dmi.rs`, `vt.rs` | thermal zones and hwmon, RAPL, SMBIOS strings, `class/tty/tty0/active` |
| `kern.rs` | `/sys/kernel` (`uevent_seqnum`, `security/`) and `/sys/module/<name>/{initstate,coresize,refcnt,taint,parameters/,holders/}` for every module |
| `params.rs` | `/sys/module/<module>/parameters/<name>` of built-in parts |
| `f2fs.rs` | `/sys/fs/f2fs/<dev>/` per mounted volume, read-only, with `feature_list/` |

- A `store` in sysfs requires the initial user namespace and `CAP_DAC_OVERRIDE`, not just uid 0.
- **Module parameters.** `module.param=value` tokens of the kernel command line show read-only. The table in `params.rs` (`vfs.fast`, `f2fs.mra`, `f2fs.fsync_delay_ms`) is 0644: it shows the value in force and root of the initial user namespace can write it (`EINVAL` for anything but a decimal number in range). A loadable module registers its own with `kapi_param_register`; the files go with the module.
- `Serve::canon` records the symlink-resolved path in open files, so `/proc/self/fd` of a directory opened through a link names the real directory.
- The cleaner tunables of Linux's f2fs (`gc_urgent` and the like) are absent on purpose: blocks are updated in place here and there is no segment cleaner for them to act on.

### Registry events are pushed

Nothing walks a registry on a timer. `servers/vfs/src/sysfs_ev.rs`: `emit(areas)` is lock-free, callable from any context, sets an area bit (`BLOCK`, `INPUT`, `DRM`, `V4L`, `CLASS`, `CPU`, `ACPI`, `MODULE`, `USB`, `THERMAL`, `POWERCAP`, `F2FS`) and bumps the uevent sequence number. Before every request, in process context, `apply_events` takes the bits, refreshes the registry roots of each area and bumps the mount's cache epoch. An unplugged node answers `ENOENT` and a plugged one appears at once.

Only such an event forgets a vanished node. A failed provider lookup inside a request (for example from a caller in a chroot) answers that caller and does not drop a node that others can see. The one-second lifetime of provider entries only bounds how long the name cache may keep a name between two requests.

## Tests

- Host: `servers/fscore/tests/synth.rs`, `synth_clock.rs`, `number_listing.rs`.
- Suite `systree`: tree checks, `mnttest sysfsmount` (`mount -t sysfs` in the root namespace, in a new mount namespace and in a user, mount and network namespace of uid 1000, mounted twice, with an alarm so that a hang fails), `mnttest sysfshotplug` (a uinput device appears in and leaves `/sys/class/input`, `uevent_seqnum` moves).
- Suite `usbunplug` checks that an unplugged disk leaves `/sys/class/block` and returns.
