# synth: synthetic-tree filesystem and sysfs on it (lane kernfs, 2026-12-09)

> **Record.** Built; `/sys` and `/proc` are on it. Current description: [fscore](../servers/fscore.md).

`fscore::synth` (`servers/fscore/src/synth.rs`, host-tested in `servers/fscore/tests/synth.rs`) is the shared base for
filesystems whose content is generated, not stored (Linux kernfs). `servers/sysfs` is its first user; procfs (lane 17)
reuses it unchanged, so nothing sysfs-specific is in `synth`.

## synth
* **Nodes**: `Kind::Dir(Option<DirProvider>)`, `Attr{show, store, size}`, `Seq{next}`, `Pages{show}`, `Link(Fixed | Dyn)`, `Bin(bytes)`. A `Spec` adds
  permission bits and uid/gid; `chmod`/`chown` are stored per node (udev rules).
* **Static tree**: `Synth::add / add_path / remove / remove_path / set_provider / notify`. Inode numbers are a
  never-reused counter; children are `BTreeMap<name, ino>` plus an insertion-order map, so lookup is O(log n) and the
  readdir cookie is the creation sequence (stable across removals). `nlink = 2 + subdirectories`.
* **Providers** (`DirProvider::{lookup(name), entry(idx)}`): children owned by a registry (input devices, block devices,
  DRM connectors). Lookup is the provider's own O(1); every provider child is interned by `(dir, name)` so its inode
  number is stable while it exists. Provider entries are revalidated on `getattr/open/readlink/iget` (ESTALE once the
  provider no longer has the name) and carry a 1 s entry/attr TTL (static nodes: forever), negative lookups 1 s.
  readdir lists the static children first (cookie < 2^40), then the provider's by index (cookie 2^40 + idx + 1).
* **Reads**: seq-file semantics. `show` runs when a handle reads at offset 0 (or its first read); later offsets are cut
  from that handle's snapshot, so a value changing between two `read(2)` calls never tears. Nothing regenerates a tree
  per read. Attributes report size 4096 (Linux), `Bin` the exact length, links the target length. Open files are
  `DIRECT_IO` (never page-cached). `read_user` (pread path) takes a fresh snapshot.
* **Text that grows with the system** must not be one kernel block (that fails on fragmented memory). `Kind::Seq` makes it
  while it is read, like Linux's `seq_file`: `next(cursor, piece)` appends the next whole records (about a page) and moves the
  cursor, which the producer defines (maps: an address; argument lists: a byte). The handle keeps one piece and what the producer wants to
  remember (`SeqCur::aux`, to be checked against the present before use); a small read, a
  `pread` or an `lseek` is served from it or by making the text again up to the offset. A list that changes during the read
  goes on at the next record. `Kind::Pages` is for a table that must come from one moment (mounts): a snapshot per handle in
  page-sized pieces (`fscore::text::Text`). Both can fail: ENOMEM for the reader, or a short read when data was already copied.
* **Writes**: `store(data, cx)`, only on attributes that have one (open for write is EACCES otherwise); other mutations are
  EPERM (`create/link/unlink/rename`). `setattr(SIZE)` is ignored (O_TRUNC redirects work, as in Linux kernfs). A write longer
  than 4096 is cut to 4096 (the count returned is what was taken). The sysfs `store`s require the initial userns and
  CAP_DAC_OVERRIDE (`uevent_helper`, legacy class attributes), not just uid 0.
* **poll/notify**: `notify(ino)` bumps the node version and calls the tree's waker (`set_waker`); a handle that has read an older
  version polls `POLLPRI|POLLERR` (`sysfs_notify`); a read at offset 0 re-arms it. Wired for the sysfs mount: the VFS poll probe of
  a `MountedFile` whose port is `fscore::serve::poll_port()` asks `Serve::poll_file` (`FileOps::poll_edge` gives the wake index and
  the version as edge seq) and reports the exact key `poll_key(poll_class::SYSFS, ino)`, which the waker wakes (`wake_poll_key_soon`).
  Every other mounted file keeps the static always-ready probe (one atomic compare). Test attribute: `/sys/kernel/notify_test`.
* **Copying** to/from the caller goes through two function pointers (`Synth::with_copy`); the kernel passes the faulting-safe
  `sched::uaccess::copy_raw` (returns bytes NOT copied), host tests use memcpy.

## sysfs
* `sysfs_server::mount(rpi5)` registers a `Synth` at `/sys` at boot (`kernel/src/init.rs`; `sysfs.synth=0` on the kernel
  command line leaves /sys to an older image). It is a normal fscore mount (`fscore::serve::Serve`), so permissions,
  symlink walking, st_dev, mountinfo (`sysfs`), mount-namespace aliases (`mount -t sysfs`) and `open_by_handle_at` use the
  generic paths.
* `tree::build` is what `scripts/mkfs-f2fs-populated.py` used to stage on the disk image (now deleted; only the `/sys` mount
  point stays): `bus/{pci,platform}`, `class/*`, `dev/{char,block}`, the DRM device under `devices/pci0000:00/<slot>` (or
  `devices/platform/axi/2000000.v3d` on rpi5) with `vendor/device/class/config/uevent/...`, real symlinks
  `class/drm/<node>`, `dev/char/226:N` -> `../../devices/.../drm/<node>`, `<node>/device -> ../..`, `<node>/subsystem`,
  `<dev>/subsystem`, `<dev>/driver -> .../bus/pci/drivers/virtio-pci`, `bus/pci/devices/<slot>`, `/sys/block -> class/block`.
* The five hook-backed synthesisers stay in `servers/vfs` (block, power/backlight/rtc/leds + cpu + ACPI tables
  (`sysclass`), input, DRM connectors, V4L2); `servers/sysfs/src/legacy.rs` adapts all of them at once to a
  `DirProvider` through `sysclass::{link,dir,attr,dirent,write}` / `block::sysfs_*`, attached at `class/{block,drm,input,
  power_supply,backlight}`, `dev/{char,block}`, `devices/system/cpu`, `firmware/acpi/tables` and the DRM card directory
  (the static children are skipped in the listing). Their link/dir/attr answers become real symlinks, directories and
  attributes (video-writable backlight attrs 0664 gid 44, ACPI tables 0400).

## Registry events (push, no polling)
`servers/vfs/src/sysfs_ev.rs`: `emit(areas)` (lock-free, any context) ORs an area bit (`BLOCK INPUT DRM V4L CLASS CPU ACPI MODULE`)
and bumps the uevent sequence number. Emitters: block (`sync_disks` finding new disks, `retire_removed`), evdev `hp_broadcast`
(input add/remove, DRM `change`), v4l2 `sysfs_add`, `sysclass::set_sysclass_ops/set_acpi_tables`, attribute writes through
`legacy.rs` (backlight), the kmod registry (add / state / remove). `servers/sysfs/src/lib.rs::apply_events()` runs before every
fscore request in process context: it `take()`s the bits and calls `Synth::refresh(root)` on the registry roots of each area
(`AREAS`) and bumps the mount's dcache epoch (`Serve::bump_ns_gen`), so unplugged nodes answer ENOENT and plugged ones appear at
once. Provider-made nodes are revalidated; only this explicit event forgets a vanished node (a failed provider lookup in a
request, e.g. from a chrooted caller, answers ESTALE/ENOENT to that caller without dropping a node others can see), and every
revalidated node is `notify`'d unconditionally (no before/after `show()` snapshots). Nothing walks a registry on a timer; the 1 s entry TTL only bounds how long the
kernel-side dentry cache may keep a name between two requests. `/sys/kernel/uevent_seqnum` is the bus sequence number.

## The path intercepts are gone
`/sys` is answered only by the synth mount (plus `/sys/fs/cgroup`, a separate cgroup2 mount): the VFS no longer has `sysclass`/`block`
/`sysdrm`/DRM-identity branches for open/stat/getdents/readlink/statfs/handles (`servers/vfs/src/lib.rs`). The GPU backend's PCI
identity (`drm_sysfs_attr`) is read by the device attributes of the tree (`tree.rs::pci_attr`, plus `BackendAttrs` for names only a
backend has). `fscore::serve::Serve::canon` records the symlink-resolved path in open files (`/proc/self/fd` of a directory opened
through a link, `card0-HDMI-A-1`), set for sysfs. Registered at `class/{rtc,leds,video4linux,media}`, `power`, `devices/cpu` too.

## /sys/kernel, /sys/module
`servers/sysfs/src/kern.rs`: `/sys/module/<name>/{initstate,coresize,refcnt,taint,parameters/,holders/}` for every module in the kmod
registry (names from `arch_kmod_report`; a loadable module registers its changeable settings with `kapi_param_register`), `/sys/kernel/uevent_seqnum`,
`/sys/kernel/security/` (empty directory, the mount point). `/sys/fs/cgroup` stays the cgroup2 mount point.

## Tests
Suite `systree`: tree checks, `mnttest sysfsmount` (`mount -t sysfs none DIR` in the root namespace, a new mount namespace and a
uid-1000 user+mount+net namespace, mounted twice, with an alarm so a hang fails), `mnttest sysfshotplug` (uinput device appears in
and leaves `/sys/class/input`, `uevent_seqnum` moves). `usbunplug` also checks that the unplugged disk leaves `/sys/class/block` and
returns on re-plug. The `mount -t sysfs` hang of the first lane could not be reproduced on either arch after merging main (the
regression test stays); the fix `mnttest mountinfo_*` (nested `strtok`) and the cgroup2 mountinfo parent (was literal 1, now the /sys
mount) are from this lane.

## Not done (open)
* `/sys/fs/f2fs/<dev>/` is read-only (`servers/sysfs/src/f2fs.rs`: cp_version, features, free_segments, main_blkaddr, read_only, segment_count_main, valid_blocks, valid_nodes; list from `f2fs_server::sysfs_mounts`, refreshed by `sysfs_ev::F2FS` on mount/unmount). `feature_list/` says for each of Linux's features if the volume has it.
* Module parameters: `/sys/module/<m>/parameters/<p>` come from `module.param=value` tokens of the kernel command line plus
  `module.sig_enforce` (`arch_kmod_params`), read-only, and from the table in `servers/sysfs/src/params.rs`: `vfs.fast`, `f2fs.mra` and
  `f2fs.fsync_delay_ms` are 0644, show the value in force and can be written by root of the initial user namespace (EINVAL for
  anything but a decimal number in range). A built-in module with parameters has only `parameters/`. An =m module registers
  its own with `kapi_param_register` (`kernel/src/kmod/exports/param.rs`; `e1000e.debug`, `hello.level`): the calls into the module go
  through its gate and the files go with it.
* f2fs `gc_urgent` and the other cleaner tunables of Linux have nothing to act on here: blocks are updated in place and there is no
  segment cleaner.
* Attribute `show` snapshots are kept per handle; only the requested window is copied out of the lock.
