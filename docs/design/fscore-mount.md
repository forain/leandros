# fscore design: mount API, type registry and further mounts

`fsopen`, `fsconfig`, `fsmount`, `fspick`, `move_mount` of an fsmount descriptor, `mount_setattr` and `mount(2)` share one configuration and one mount path, and every file-system type is an entry of one registry. All of it is built. This page records how the pieces fit and why; what a user sees is in [Filesystems](../servers/filesystems.md) and [Namespaces](../kernel/namespaces.md), the layer as a whole in [fscore](../servers/fscore.md).

Related records: [`Serve`](fscore-serve.md), [page cache](fscore-filemap.md), [memfs](fscore-memfs.md), [synthetic trees](fscore-synth.md), [/proc](fscore-procfs.md), [module ABI](fs-module-abi.md), [overlay](overlay.md).

## Pieces

- **`fscore::mountapi`** (no kernel state, host-tested): the table `BUILTIN` of types with their flags and parameter tables, and `FsContext` with `set_flag`, `set_string`, `set_binary`, `set_fd_or_path` and `parse_monolithic`. Each validates against the type's table plus `COMMON` (`ro`, `rw`, `sync`, `dirsync`, `silent`, `lazytime`, `mand`, security contexts, `source`). An unknown or malformed parameter is `EINVAL` and a log line `e <fs>: Unknown parameter 'x'` (`w ` and `i ` for warnings and information).
- **`vfs::fsctx`**: the contexts behind the descriptors. `read(2)` returns one log message per call and consumes it; `ENODATA` when there is none, `EMSGSIZE` when the buffer is smaller than the next message.
- **`kernel/src/fstype.rs`**: the registry of types and the mount path of `Serve`-based file systems.
- **Kernel** (`kernel/src/syscall.rs`, "fs_context mount API"): the syscalls.

| Type | Flags |
|---|---|
| tmpfs, proc, sysfs, devpts, mqueue, cgroup2, overlay, fuse | `USERNS_MOUNT` |
| f2fs, xfs, vfat, exfat, ext4, ext3, ext2, fuseblk | `REQUIRES_DEV` |
| nfs, nfs4 (with `CONFIG_NFS_FS`) | `NET` |
| devtmpfs | none |

`fuse.<sub>` is the type `fuse`, `fuseblk.<sub>` is `fuseblk`. The flags mirror Linux's `FS_REQUIRES_DEV` and `FS_USERNS_MOUNT`.

## Flow

```
fsopen(type)          -> fd, phase Config      (needs the right to mount; unknown type: ENODEV)
fsconfig SET_*        -> table check, log      (EBUSY outside Config/Reconfig)
fsconfig CMD_CREATE   -> phase Created         (EINVAL without source for REQUIRES_DEV types;
                                                EPERM unless USERNS_MOUNT or host CAP_SYS_ADMIN)
fsmount(fd, attrs)    -> new fd, phase Mount   (MOUNT_ATTR_RDONLY/NOSUID/NODEV/NOEXEC/NOATIME/
                                                STRICTATIME/NODIRATIME; IDMAP and unknown: EINVAL)
move_mount(fd, "", dfd, path, F_EMPTY_PATH)
                      -> the mount is made now, phase Attached
fspick(dfd, path)     -> fd, phase Reconfig for the mount at exactly `path` (EINVAL otherwise)
fsconfig RECONFIGURE  -> read-only <-> read-write of that mount; other valid parameters are
                         logged as accepted and not applied
```

## Decisions

- **The mount is made at `move_mount`, by the code of `mount(2)`.** `fsctx_attach` hands the frozen context (source, type, flags, option string) to the same `do_mount` as kernel slices. The permission checks (`CAP_SYS_ADMIN` over the owner of the mount namespace, the user-namespace rules of the type, `fully_visible` for proc and sysfs), the per-mount flags and the dispatch to the file system are therefore the same by construction; two mount paths would drift apart.
- **The price:** the descriptor of `fsmount` is not a real detached mount. A failure inside the file system (a bad source) shows at `move_mount`, not at `CMD_CREATE` or `fsmount`. `mount_setattr` on the descriptor changes the frozen flags before the attach and the attached mount afterwards.
- **A source is resolved when it is set.** A device or path given with `fsconfig` is resolved and pinned at that moment, so a later rename cannot change what gets mounted.
- **`mount(2)` validates with the same parser** for the types whose table is complete (`strict_in_mount`: tmpfs, proc, sysfs, devpts, mqueue, cgroup2): an unknown option is `EINVAL` as on Linux. The disk file systems and FUSE keep their own option parsers for `mount(2)`; their tables serve `fsconfig`.
- **Reconfigure changes read-only and read-write only.**
- `/bin/mount` in the image is the in-tree tool and calls `mount(2)`; util-linux from apk uses the new calls.

## Type registry

`sys_mount`, `sys_umount2`, the remount paths and `fsopen`/`fspick` call `fstype::get(name)` and use the type's `mount`, `umount`, `remount` and `reconf` entries and its parameter table. No mount path names a file-system crate.

- An unknown type is `ENODEV`. `get_or_load` loads a module by its `fs <name>` alias first.
- **Pins make unloading safe.** `get` returns a `TypeRef`; a mount keeps one while it is mounted, and `unregister` is `EBUSY` while one is held. A module registers at init and unregisters at exit.
- `serve_mount` and `serve_unmount` are the one mount path of `Serve`-based file systems: a kernel-owned port, the `Serve`, the write fence, the mount-table entry, the fast path, and at unmount the drop of the page cache over the mount's key range.
- `fstype::dev_mounted` answers "is this block device mounted" for every type.
- `/proc/filesystems` is generated from the registry in the Linux format (`nodev\t<name>` or `\t<name>`).

## What a module may see

The split of `fscore` prepared file systems as loadable modules ([module ABI](fs-module-abi.md)).

- **The `kernel` feature** of the crate holds everything with state: the fast-path table, `serve`, `registry`, `memstore`, `kstore`, `syncer`, `detach`. Without it (`--no-default-features`) the crate is the part a module sees: types, errors, traits, the protocol, ACLs, `dio`, `range`, `mountapi`.
- **Plain data crosses the boundary.** `Cx` is `repr(C)` with the groups inline, 160 bytes, no allocation per request. `Attr`, `SetAttr`, `Entry`, `StatFs`, `DirtyPage` are `repr(C)`; constant assertions pin the sizes.
- **One generic fast path.** Every `Serve`-based file system is reached through the kernel's `ServeFast`. A module never installs a `FastFs` of its own: a backend that lives in module text is a use after unload. f2fs, memfs and the built-in FUSE keep theirs.
- **The kernel reads the page cache for the file system.** A type that sets `FsFeatures::PCREAD` implements no `read_user`: `Serve::read_at` runs `filemap` with the file system's `read_run` as the fill. xfs therefore names neither `filemap` nor the cache keys, and a cached 4 KiB read became three times faster (13.2 to 4.6 microseconds) because the old path parsed the inode on every read.
- **One seam per crate.** xfs names kernel crates only in `servers/xfs/src/kenv.rs`; `tests/xfs/fence-test.sh` checks that and that no other file reaches a block write path.

## A volume mounted more than once

- A disk, NFS or fuseblk file system mounted in a mount namespace of its own needs `CAP_SYS_ADMIN` in the initial user namespace. It is served at a hidden root (`mnt::sb_create`) and goes with its last mount.
- **Doors.** A further mount of an f2fs volume is a second entry of the volume in the routing table at a hidden path (`/.leandros-sb/vol/<port>-<n>`, `Registry::add_door`), which is the source of an alias. The routing table maps path prefixes to mounts, so a second way into a volume needs a second prefix; the door gives one without a second superblock.
  - What is mounted on or below one mount point does not show at the other. Rename and link between two mounts of a volume are `EXDEV`.
  - An open file keeps the door in its path. Watches and mount namespaces use the volume's own path (`vfs::own_path`). A rename counts for every way into the volume (`mnt::moves`).
  - A lazily unmounted further mount keeps its door until the last file opened through it is closed. When the first mount goes, the volume takes the flags of the mount that takes over. A path translated before a door closed still leads to the volume while it is mounted (`Snapshot::closed_door`).
  - In the initial namespace, a tmpfs or a bind over a further mount point is `EBUSY`, and a volume with a mount on or below a further mount point cannot be unmounted there. Linux allows both.
- Bind mounts have no door: they name a path, so what is mounted on their source shows in them.
- For xfs, vfat, exfat and ext4/3/2 the same holds only with `fs.sharedmnt=1` on the kernel command line (`fstype::mount_further`, suite `sharedmnt`). Without it a second mount of their device is `EBUSY`.

## Stacking

`fscore::stack` (`Layer`, `pin_port`, `unpin_port`) is what a stacking file system uses to hold other mounts. The overlay resolves each layer directory to a `Layer` at mount time and pins the layer's mount, so `umount(2)` of a mount an overlay stands on is `EBUSY` (not with `MNT_DETACH`). See [overlay](overlay.md).

## Tests

- `vfstest`: `fsctx_tmpfs`, `fsctx_params`, `fsctx_attr`, `fsctx_reconfigure`, `fsctx_perm`, `fsctx_ns0`, `fsctx_many_live` (200 live fsmount instances).
- `mnttest`: `newapi_enosys` (error paths).
- Host: `mountapi::tests` (`cargo test -p fscore --no-default-features --target x86_64-unknown-linux-gnu`); everything including the stateful parts with the default features.
