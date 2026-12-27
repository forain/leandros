# fscore mount API (lane mountapi)

> **Record.** Built. Current description: [Filesystems](../servers/filesystems.md) and [Namespaces](../kernel/namespaces.md).

fsopen/fsconfig/fsmount/fspick, move_mount of an fsmount fd, and mount(2) share one
configuration and mount path.

## Pieces

* `fscore::mountapi` (host-testable, `cargo test --lib --no-default-features`):
  * `TypeRegistry` of `FsType`s plus the builtin table `BUILTIN` (name, `FsTypeFlags`, parameter
    table) for tmpfs, proc, sysfs, devpts, mqueue, cgroup2, devtmpfs, overlay, f2fs, xfs, fuse,
    fuseblk. `fuse.<sub>` is the `fuse` type, `fuseblk.<sub>` is `fuseblk`. `REQUIRES_DEV` / `USERNS_MOUNT` mirror Linux's
    `FS_REQUIRES_DEV` / `FS_USERNS_MOUNT` (userns-mountable: tmpfs, proc, sysfs, devpts, mqueue,
    cgroup2, overlay, fuse).
  * `FsContext` methods `set_flag/set_string/set_binary/set_fd_or_path/parse_monolithic`. Each
    validates against the type's table plus `COMMON` (ro, rw, sync, dirsync, silent, lazytime,
    mand, security contexts, `source`). Unknown or malformed parameter: EINVAL and a log line
    `e <fs>: Unknown parameter 'x'` (`w `/`i ` for warnings/info), newline terminated.
* `vfs::fsctx`: table of contexts behind the fds (`VnodeKind::FsCtx`, one reference per fd copy).
  `read(2)` returns one log message per call, consumed; ENODATA when empty, EMSGSIZE if the
  buffer is smaller than the next message.
* Kernel (`kernel/src/syscall.rs`, "fs_context mount API"): `sys_fsopen/fsconfig/fsmount/fspick`.

## Flow

```
fsopen(type)          -> fd, phase Config      (may_mount; ENODEV unknown type)
fsconfig SET_*        -> table check, log      (EBUSY outside Config/Reconfig)
fsconfig CMD_CREATE   -> phase Created         (EINVAL without source for REQUIRES_DEV types;
                                                EPERM unless USERNS_MOUNT or host CAP_SYS_ADMIN)
fsmount(fd, attrs)    -> new fd, phase Mount   (MOUNT_ATTR_RDONLY/NOSUID/NODEV/NOEXEC/NOATIME/
                                                STRICTATIME/NODIRATIME; IDMAP and unknown: EINVAL)
move_mount(fd, "", dfd, path, F_EMPTY_PATH)
                      -> sys_mount(source, path, type, MS_* attrs, data)
fspick(dfd, path)     -> fd, phase Reconfig for the mount at exactly `path` (EINVAL otherwise)
fsconfig RECONFIGURE  -> ro<->rw of that mount (mount namespaces: `mnt::setattr`; ns 0: f2fs
                         `remount_by_port`, alias mounts `set_flags`); other valid parameters are
                         logged as accepted-not-applied
```

`move_mount` with an fsmount fd works in every mount namespace including ns 0 (the open_tree
clone case keeps its ns-0 ENOSYS). The mount itself is performed at move_mount time by calling
`sys_mount` with the frozen context rendered as source/type/flags/data string, so the permission
checks (CAP_SYS_ADMIN over the mount-namespace owner, userns type rules, `fully_visible` for
proc/sysfs), the per-mount flag enforcement and the per-filesystem dispatch are identical to
mount(2) by construction. The rendered strings reach `sys_mount` as staged kernel strings:
`copy_user_str` resolves pointers at or above `KSTAGE_BASE` (no user address) from a table.

## mount(2) and fstab

mount(2) validates the option string with the same `parse_monolithic` for the types whose
parameter table is complete (`strict_in_mount`: tmpfs, proc, sysfs, devpts, mqueue, cgroup2);
unknown options are EINVAL as on Linux, with the log lines on the serial console (`[MNT] mount(2)`).
f2fs/xfs/fuse keep their own parsers (their tables are used by fsconfig only). fstab entries go
through mount(2) so they are covered.

## Known limits

* A frozen mount is not a real detached mount: a failure inside the filesystem (bad source,
  mkfs missing) shows at move_mount, not at CMD_CREATE/fsmount; open_tree/mount_setattr/fchdir on
  an fsmount fd are EINVAL.
* A disk, NFS or fuseblk file system mounted in a mount namespace of its own needs `CAP_SYS_ADMIN` in the initial user namespace.
  It is served at a hidden root (`mnt::sb_create`) and goes with its last mount. A volume that is mounted already, in any
  namespace, is EBUSY there (Linux shows the same superblock again).
* A further mount of an f2fs volume goes by a **door**: a second entry of the volume in the routing table at a hidden path
  (`/.leandros-sb/vol/<port>-<n>`, `Registry::add_door`), which is the source of its alias. What is mounted on or below one mount point
  does not show at the other. An open file keeps the door in its path; watches and mount namespaces use the
  volume's own path (`vfs::own_path`). In ns 0, a tmpfs or a bind over a *further* mount point is EBUSY (the alias table has one entry
  for each place; Linux allows it), and a volume with a mount on or below a further mount point cannot be unmounted there.
  Rename and link between two mounts of a volume are EXDEV. A lazily unmounted further mount keeps its
  door until the last file opened through it is closed, and a bind of a directory below one keeps it as well. When the first mount
  goes, the volume takes the flags of the one that takes over, and the door of that one closes. A path that was translated before a
  door closed still leads to the volume while it is mounted (`Snapshot::closed_door`). A rename counts for every way into the volume (`mnt::moves`).
  Bind mounts have no door: they still name a path, so what is mounted on their source shows in them.
  With `fs.sharedmnt=1` on the kernel command line the same holds for xfs, vfat, exfat and ext4/3/2 (`fstype::mount_further`,
  `leave_shared`; suite `sharedmnt`). Without it a second mount of their device is EBUSY.
* Reconfigure changes ro/rw only.
* The shipped `/bin/mount` is the in-tree minimal tool (`-o ro|rw|remount` only), not util-linux,
  so it does not use the new API; util-linux from apk would pick fsopen automatically.
* The overlay table is present for fsconfig validation; mount(2) of `overlay` works for read-only overlays on Serve-backed layers (lane ovl1, docs/design/overlay.md); the fsconfig/fsmount path renders the same option string, so it reaches the same `mount_overlay`.

Tests: vfstest `fsctx_tmpfs`, `fsctx_params`, `fsctx_attr`, `fsctx_reconfigure`, `fsctx_perm`,
`fsctx_ns0`; mnttest `newapi_enosys` (error paths); fscore `mountapi::tests`.

## File-system type registry (lane fsregistry)

`kernel/src/fstype.rs` holds the one global table of file-system types. `sys_mount`, `sys_umount2`, the
remount paths (mount(2) and fsconfig reconfigure) and `fsopen`/`fspick`/`mount_data_check` call
`fstype::get(name)` (`fuse.<sub>` is `fuse`, `fuseblk.<sub>` is `fuseblk`) and use the type's `mount` / `umount` / `remount` /
`reconf` entry points and its `mountapi::TypeEntry` parameter table; no mount path names a
file-system crate. An unknown type is ENODEV (Linux); a registered type without a `mount` entry
(alias-served proc/sysfs/devtmpfs/devpts/mqueue/cgroup2 reach mount through the alias path) is EINVAL as before.

- Pin: `get` returns a `TypeRef`; a Serve mount keeps one while mounted. `unregister` is EBUSY while a
  pin is held. Everything is built in today; a module registers at init and unregisters at exit, and
  the pin count is what makes unload safe. The `&'static TypeEntry` kept by an fs_context is a
  built-in-only shortcut (a module needs interned tables, lane kfsabi).
- `serve_mount(ty, dev, mp, ro, fence, build)` / `serve_unmount(mp)`: the one mount path of Serve-based
  file systems (kernel-owned port, `Serve`, write fence, mount-table entry, `SERVE_FAST`, page-cache
  drop over the mount's key range at unmount). Built-in xfs is the first user (`xfs_server::get_tree`);
  its old private request path and mount table are gone. `fstype::dev_mounted` replaces the per-fs
  "is this block device mounted" checks in init.
- `/proc/filesystems` is generated from the registry in Linux format (`nodev\t<name>` / `\t<name>`). tmpfs, fuse, xfs, f2fs, proc, sysfs, devtmpfs, devpts, mqueue, cgroup2.

## fscore split and the xfs kenv seam (lane fscoresplit)

Preparation for file systems as loadable modules; everything is still built in (`=y`)
and behaves the same.

- **`kernel` feature of `fscore`.** Everything stateful lives behind it: the fast-path table
  (`fast::{bind,attach,detach,pread,...}`, now `fast/table.rs`), `serve` (the per-port registry, per-mount
  handlers, dcache/icache), `registry`, `filemap`, `memstore`, `kstore` (`kstore` implies `kernel`) and the ipc
  `legacy` hook. `--no-default-features` is the module-facing subset: `types`, `errno`, `traits`, `proto`, `open`,
  `acl`, `dio`, `range`, `mountapi`, `testfs`, and the pure parts of `fast` (the `FastFs` trait and the page-cache
  key arithmetic). It builds and its host tests run (`cargo test -p fscore --no-default-features --target
  x86_64-unknown-linux-gnu`), but it leaves out the tests of the stateful parts (filemap, serve, syncer, ...), which need the default
  feature (`required-features`): `cargo test -p fscore --target x86_64-unknown-linux-gnu` runs everything.
- **Plain data across the boundary.** `Cx` is `repr(C)` with the groups inline (`groups[32]` + `ngroups`,
  `set_groups`/`groups()`), 160 bytes, no allocation per request. `Attr`, `SetAttr`, `Entry`, `StatFs`,
  `DirtyPage`, `QIds`, `DQuot` are `repr(C)`; the id newtypes are `repr(transparent)`. Const assertions pin the
  sizes. (`Attr.gen` moved next to `blksize` so the struct has no implicit padding.)
- **One generic fast path.** Every Serve-based file system is served by the kernel's `ServeFast`
  (`kernel/src/fstype.rs`); a module never installs its own `FastFs` (an installed backend that lives in module
  text is a use-after-unload hazard). memfs, fuse and f2fs keep their built-in `FastFs`.
- **Kernel-generic page-cache read.** A type that sets `FsFeatures::PCREAD` does not implement `read_user`:
  `Serve::read_at` runs `fscore::filemap` over the shared page store with the file system's own
  `AddressSpaceOps::read_run` as the fill (hit path, readahead, uncached fallback for non-regular inodes; the
  size and file type come from `getattr`). The per-inode error state (`Mappings`) and the superblock id live in
  the `Serve`. xfs uses it, so its crate no longer names `filemap`, `kstore` or the page-cache keys.
- **`drop_caches`.** `echo 2 > /proc/sys/vm/drop_caches` calls `fscore::serve::drop_block_caches()`, which calls
  `SuperOps::drop_block_caches` on every mounted Serve file system (xfs clears its metadata block cache at
  once; it was a global generation counter each mount polled).
- **xfs kenv seam.** `servers/xfs/src/kenv.rs` is the only file of the crate that names a kernel crate:
  `blk_read`, `blk_has_xfs`, `free_bytes`, `makedev`, `log`, `log_dec`. `lib.rs`/`fsimpl.rs` use
  `kenv` + `fscore` + `xfs-core`/`xfs-log` only, so a later lane builds the same sources as `=m` over a
  `kmod-kapi` implementation of those six functions. `tests/xfs/fence-test.sh` checks both the absence of any
  block write path and that nothing but `kenv.rs` reaches a kernel crate.
- **Not done here (lane kfsabi).** Interned type/fs names (`FsInfo::name` and the registry still hold
  `&'static str`), the C-ABI tables and `ModFs`.

### fscoresplit measurements (perfab fs_xfs, x86_64 KVM, L only, 3 interleaved rounds x 5 reps, medians)

Before = fsregistry (a3e31d25), after = fscoresplit. Host noise between runs far exceeds 3% on the cold rows, so
only interleaved runs are compared (a back-to-back rerun of the same "before" image moved randread_cold from 47.6 to
79.3 us). stat_hot_t1 2574 -> 2789 ns (+8%, the single-thread stat path is untouched by this lane: noise, the
quiet runs gave 2550 vs 2530), stat_hot_t4 10768 -> 10467, open_close_t1 3691 -> 3568, open_close_t4 14037 ->
12405, exec_small 162 -> 139 us, randread_4k_cached 13.2 -> 4.6 us (the old path parsed the inode on every read;
the generic path takes size/type from the attribute cache), randread_4k_cold 71.8 -> 56.4 us, seqread_cached 5.3
-> 8.0 GB/s, mmap_fault_cached +3.5% and mmap_fault_cold +4.9% (inside the run-to-run IQR).

## Stacking layer (lane ovl1)

`fscore::stack` (`Layer`, `ReadFn`, `pin_port`/`unpin_port`/`pinned`) is the generic "path -> mounted fs handle + ops with
refcounts" a stacking file system uses; the overlay resolves each layer directory to a `Layer` at mount time and pins the
layer's mount port, so `umount(2)` of a mount an overlay stands on is EBUSY (not with MNT_DETACH). See
docs/design/overlay.md.
