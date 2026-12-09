# synth: synthetic-tree filesystem and sysfs on it (lane kernfs, 2026-12-09)

`fscore::synth` (`servers/fscore/src/synth.rs`, host-tested in `servers/fscore/tests/synth.rs`) is the shared base for
filesystems whose content is generated, not stored (Linux kernfs). `servers/sysfs` is its first user; procfs (lane 17)
reuses it unchanged, so nothing sysfs-specific is in `synth`.

## synth
* **Nodes**: `Kind::Dir(Option<DirProvider>)`, `Attr{show, store, size}`, `Link(Fixed | Dyn)`, `Bin(bytes)`. A `Spec` adds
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
* **Writes**: `store(data, cx)`, only on attributes that have one (open for write is EACCES otherwise); other mutations are
  EPERM (`create/link/unlink/rename`, `truncate`).
* **poll/notify**: `notify(ino)` bumps the node version; a handle that has read an older version polls
  `POLLPRI|POLLERR` (`sysfs_notify`); a read at offset 0 or a store re-arms it.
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

## Not done (open)
* The path intercepts in `servers/vfs/src/lib.rs` (about 60 call sites that answer `/sys/class/block`, `sysclass`, `sysdrm`
  attribute stat/open/readdir/readlink before the mount lookup) still run first. The same paths are now also answered by
  the synth mount (so bind mounts, mount-namespace aliases and `open_by_handle_at` see one tree), but deleting the intercepts
  and moving the five registries to push `add/remove/notify` into the `Synth` (instead of being polled) is the next step;
  `Synth::notify` is ready for it.
* `/sys/fs/f2fs/<dev>` attributes, `/sys/kernel`, `/sys/module`, uevent `add/remove` broadcasts are not generated.
* Attribute `show` snapshots are cloned per read window (attributes are page-sized); a zero-copy window needs the lock held
  across the user copy.
