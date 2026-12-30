# fscore: the shared file-system layer

[`servers/fscore`](../../servers/fscore) is the one implementation of everything that is the same for every file system: path walking, permission checks, the directory-entry and inode caches, the page cache and shared file mappings, the mount API and the type registry. A file system supplies only what is specific to it (an on-disk format, a network protocol, a synthetic tree) through four traits (`SuperOps`, `InodeOps`, `FileOps`, `AddressSpaceOps`) and is wrapped in a `Serve`, the generic request handler of one mount. Since December 2026 nearly every filesystem the system mounts goes this way.

## Overview

| File system | Crate | Runs on fscore since | Notes |
|---|---|---|---|
| xfs | [`servers/xfs`](../../servers/xfs) | first user | read-write with log recovery; optional module |
| vfat, exfat | [`servers/fat`](../../servers/fat) | lane fatread | read-only (`RDONLY_ONLY`), read-write with `fat.rw=1` (`trait_mutations`, policy `Back`, `CASEFOLD`); FAT12/16/32 and exFAT in one module `fat.ko`, built in by default; see [filesystems.md](filesystems.md#fat) |
| ext4, ext3, ext2 | [`servers/ext4`](../../servers/ext4) | December 2026 | read-only (`RDONLY_ONLY`), log replayed in memory; `ext4` read-write in the built-in server with `ext4.rw=1` (`trait_mutations`, policy `Back`); one module `ext4.ko`, built in by default; see [filesystems.md](filesystems.md#ext4-ext3-ext2) |
| nfs, nfs4 | [`servers/nfs`](../../servers/nfs) | December 2026 | NFS 4.2 client, `REMOTE` and `NOPERM` like FUSE; off by default; see [nfs.md](nfs.md) |
| FUSE | [`servers/fuse`](../../servers/fuse) | December 2026 | page cache, writeback cache, shared mappings; optional module |
| tmpfs (memfd opt-in) | [`servers/memfs`](../../servers/memfs) | default on | one hidden superblock per tmpfs mount |
| sysfs | `fscore::synth` | default | the path intercepts in the VFS are gone |
| `/proc` | `fscore::synth` through `servers/procfs` | always | per-family migration, see below |
| `/dev` | `memfs` (devtmpfs) | always | see [filesystems.md](filesystems.md#dev-on-memfs) |
| f2fs | [`servers/f2fs`](../../servers/f2fs) | only path | the old server path was deleted (`fscore.fs=-f2fs` and `fscore=0` are ignored with a log line) |
| overlay | [`servers/overlay`](../../servers/overlay) | default | stacks other mounts; optional module |

Design records with the measurements behind each row are under [`docs/design/`](../design/): `fscore-serve`, `fscore-mount`, `fscore-memfs`, `fscore-synth`, `fscore-procfs`, `fscore-filemap`, `fscore-odirect`, `fs-range-ops`, `fs-module-abi`, `devtmpfs`, `overlay`, `colddrop`.

## How it works

### `Serve`: one handler per mount

`Serve::handle` answers every filesystem request of a mount: it walks, checks permissions, consults the caches, then calls the filesystem's trait method. The kernel reaches a mount through a generic fast path (`ServeFast`) instead of a message where it can, so a typed `open`, `close`, `stat` or page-cache `read` is a function call into the mount.

- **Walk.** Per component: `ENOTDIR`, search permission (ACL aware, before existence is revealed, so `EACCES` precedes `ENOENT`), name length, lookup, symlink. Relative symlinks are followed inside the volume (40 hops). An absolute target or a `..` above the volume root parks the walk and answers a redirect; the VFS re-dispatches (up to 8 redirects per call). A chroot jail inside the volume floors `..` at the jail depth.
- **dcache.** 1024 buckets of 8 ways, positive and negative entries, per-entry time-to-live (forever for local filesystems, one second negative for remote ones such as FUSE). The epoch is the per-mount namespace generation, so mount-table and mount-namespace changes do not touch it. A filesystem invalidates **targeted** (`inval_entry(parent, name)`, `inval_inode(ino)`) for what a mutation touched, never with a global bump. An entry holds the generation of its inode beside the number: attributes are cached and loaded by number, and those of another generation are of a file that got the number after the name was removed, so the name is looked up again.
- **Pinned inodes.** A filesystem that gives freed inode numbers out again implements `InodeOps::pin_inode(ino, generation)` / `unpin_inode`. `serve` puts them around every change that names an inode by the number a path walk found (parents of a name change included): a number that belongs to another file by now is `ESTALE`, and an inode that loses its last name meanwhile lives until the unpin. f2fs, ext4 and XFS (both read-write) do; the default does not pin. After ESTALE the path is walked a second time, as on Linux. A task that is killed finishes the change first (`must_finish_begin`), because a pin that stays would keep the number for good.
- **Per-CPU path cache.** The whole result of a successful or failed (`ENOENT`, a negative entry) path walk is cached per CPU and validated by the cache generation (`cgen`), the namespace epoch and the strict-links state, so a repeated `open`/`stat` of one path skips the walk. `fscore.pcache=0|1|verify` selects it: `0` off, `1` (default) on, `verify` re-walks every hit, compares, logs `[pcache] MISMATCH` and counts mismatches (a test aid).
- **Walk memo.** A mount that declares a short lifetime (`/proc`: 20 ms) memoises the walk of a path for the same caller, credentials and flags while no cache changed, so `open` of `/proc/<pid>/status` does not rebuild the same nodes.
- **Lazy credentials.** The caller's credentials and the filesystem `Cx` are built only when a check needs them (`LazyCred`). A caller whose mode/ACL/capabilities grant everything for the volume (`perm_all`) never builds them, which is exact, not a shortcut: the grant is computed from the same data.
- **Set-id bits and file capabilities.** `Serve::kill_priv` runs before every write, truncate, `fallocate` and `O_TRUNC` open: it removes `security.capability` whoever writes, and the set-id bits unless the caller has CAP_FSETID. A chown does both for everything but a directory, also when it names no owner and no group. The filesystem only applies the change (`CX_KILLPRIV`: from the mode the file has then). Inodes seen without capabilities are remembered until one is set, except on a remote filesystem, which is asked at every write.
- **Direct entries.** `open_direct`/`close` for memfs mounts and `Serve::stat_direct` let the kernel's open and stat paths skip the message layer. The stat path copies the path once to the stack and calls the typed `vfs::op::stat`/`close`; it applies only to mounts below `/` and outside `/proc`, `/sys` and `/dev`, because the root filesystem's `ENOENT` is not final (a symlink or an overlay may answer).
- **Open files.** The open-file table is O(1) (a chunked table whose first chunk stays allocated, so opening and closing on an empty table no longer allocates).

### Page cache, mappings, `O_DIRECT`

`fscore::filemap` is the shared page cache: filesystems implement `AddressSpaceOps` and get `read`, `write`, `mmap` faults, writeback, `fsync`/`msync` errseq reporting and `SEEK_DATA`/`SEEK_HOLE`. A filesystem that sets `FsFeatures::PCREAD` implements no `read_user`; the generic page-cache read serves it (xfs, overlay, FUSE). Writable `MAP_SHARED` mappings of a page-cache file are real shared mappings (a mapping that cannot be shared fails instead of degrading to a private copy), including FUSE. `O_DIRECT` follows Linux's alignment rule on every path. Range operations (`fallocate`, `copy_file_range`, `FICLONE`, `FIEMAP`, `chattr +i/+a`) are implemented once, with per-filesystem hooks.

A page-cache key is 24 bits of superblock id over 40 bits of inode number (`fast::key_of`). Ids are used again after about 16.7 million mounts: a new mount never gets the id of a mount that is still there (also a lazily unmounted one), of one of the last 1024 that went away, or of a file that is still cached or mapped. The registry looks for that once in 4096 mounts (`fscore::sbid`), opening a file costs nothing for it.

### Mount API

`fsopen`/`fsconfig`/`fsmount`/`fspick`, `move_mount` of an fsmount fd, `mount_setattr` and `mount(2)` share one configuration and mount path. Filesystem types live in a registry (`fstype`): a type has a parameter table, flags (`REQUIRES_DEV`, `USERNS_MOUNT`) and a `get_tree`. An unknown type is `ENODEV`. A device or path given with `fsconfig` is resolved and pinned at that moment. The crun pattern (a private procfs or sysfs opened below an fsmount fd, an fsmount moved from another mount namespace) works.

### Synthetic trees (`fscore::synth`)

A synthetic filesystem is a tree of attributes and providers declared in tables. sysfs (`/sys`, including `/sys/kernel` and `/sys/module`) is one; registries push change events into the tree instead of the tree polling. `/proc` moves onto it one family at a time:

- One predicate (`vfs_server::proc_claim`) decides which paths the synth mount answers; the old code of a migrated path is deleted, and so are the options that brought it back (`procfs.synth=0`, `procfs.piddirs=0`).
- Migrated: `/proc/self`, the root listing (batched, pid-namespace aware), `/proc/<pid>/{status,stat,statm,comm,environ,maps,smaps,smaps_rollup}`, task directories, all of `/proc/sys`.
- **Open-time gates.** A node can carry a gate evaluated once at open and kept in the handle: `environ`, `maps` and `smaps` run the same ptrace-read check as Linux (dumpable, credentials, and a token that dies at `execve`, so a handle opened before an exec reads empty); a `/proc/sys` write checks privilege at open. Before this, `maps`/`smaps` had no permission check at all.
- **Live files.** `Spec::live(open, read, write)` makes a file whose contents stay where they are: `open` asks the rights and returns what the handle keeps, `read` and `write` move pieces of a page at most, at the position of the caller, with nothing kept in between. `/proc/<pid>/mem` is one.
- Reads go by handle: chunked reads of one descriptor cut one snapshot instead of regenerating the text per 4 KiB.
- Not migrated yet: `thread-self/<file>`, `/proc/net`, the writable `comm` owner rule. A pid listing never shows a task whose pid cannot be translated into the reader's pid namespace (it used to show the kernel pid).

### Shrinkers and `drop_caches`

`mm::shrink` is a registry of shrinkers ordered by level: 0 dentry and inode names, 1 page cache, 2 filesystem metadata, 3 block layer. `echo N > /proc/sys/vm/drop_caches` runs `shrink_all`, synchronously, so a measurement after it really starts cold. With `mm.kshrink=1` (off by default), when memory stays short after page-cache reclaim, the thread `kshrink` runs the name and metadata levels too, at most every ten seconds. fscore registers `serve_names` (dcache, icache, walk memo and path cache of every mount; `drop_caches` leaves those of a tmpfs alone, as Linux does, a shortage of memory does not) and `fs_meta` (`drop_block_caches_counted`, xfs reports counts); f2fs registers `f2fs_cache` for its block cache. Counters are in `/proc/leandros_shrink`; `/proc/vmstat` is minimal; `/proc/diskstats` accounts raw block reads, so tests compare sectors read. Test: suite `droptest`.

### Filesystem modules

A filesystem can be a loadable module (`F2FS_FS`, `XFS_FS`, `FAT_FS`, `EXT4_FS`, `FUSE_FS`, `OVERLAY_FS` are `tristate`, default `y`). The built-in f2fs has a path of its own, which the kernel reaches only through [kernel/src/f2fsfs.rs](../../kernel/src/f2fsfs.rs); as a module it is a type of the generic path. The module is the unchanged server crate behind a small versioned table (`kmod_fs::shim::OPS`, ABI v3) and the `kapi_fs_*` group of kernel services; `mount -t X` autoloads it through an `fs X` alias, `rmmod` is `EBUSY` while mounted, `modules.blacklist=` makes the mount `ENODEV`. Overlay stacks other mounts, so the kernel resolves and pins the layers and **stages** them for the module (`ovl.stage=N`). See [../kernel/modules.md](../kernel/modules.md) and [fs-module-abi](../design/fs-module-abi.md).

## Kernel command-line knobs

| Knob | Default | Meaning |
|---|---|---|
| `fscore.fs=` | all on | comma list; `none` or `-xfs` keeps xfs on its old server path (f2fs and FUSE ignore the knob and `fscore=0\|1`: their old paths were deleted) |
| `fscore.pcache=` | `1` | `0` off, `1` on, `verify` compare every hit with a fresh walk |
| `tmpfs.memfs=` | `1` | `0` restores the old tmpfs in the VFS |
| `tmpfs.builtin=` | none | `all`, or a list of `tmp`, `shm`, `run`: the trees that exist from boot are memfs instances too |
| `memfd.memfs=` | `0` | `1` puts `memfd_create` on an anonymous-file memfs instance (seals, exe pin) instead of the VMO pool. `memfd_memfs` in `/proc/kobjcount` tells which one is in use, `memfd_fallbacks` how many memfds went to the pool because memfs made no file (the first one is logged too) |
| `xfs.mountro=`, `xfs.dirty=`, `xfs.cache_mb=` | `0`, recover, `8` | force read-only; `norecovery` or `refuse` for a dirty log; block cache size (1 to 256 MiB) |
| `xfs.direct=` | `1` | `0` takes xfs open/stat/close through the message path again (default: the VFS calls `Serve` directly, like f2fs and memfs) |
| `f2fs.mra=` | `8` | metadata read-ahead batch |
| `fscore.fillg=` | `1` | `0` turns off the per-shard fill guards (generation counters that stop a racing lookup from caching a stale dentry or inode) |
| `fscore.onecopy=` | `0` | overwriting cached pages: `0` copies to a buffer and then to the page, `1` straight into the pinned page (as modules do; not files in memory), `2` straight into it under the page-cache lock |
| `fscore.pattr=` | `1` | namespace mutators return the parent's post-operation attributes, which replace the cached ones in place; `0` drops and re-fetches, `2` compares |
| `vfs.fastopen=` | `1` | typed kernel open and cheaper close; `0` turns it off ([vfastopen](../development/perf/vfastopen.md)) |
| `vfs.fast=` | `0` | `1` and `2` enable the per-CPU stat and open routing memos and negative-lookup shortcuts |

## Limitations and open work

- The old f2fs and `/dev` paths are deleted (a `fscore.fs=` f2fs token or `devtmpfs.memfs=` only logs a no-op line); the old tmpfs path still exists behind `tmpfs.memfs=0`.
- `/proc` is not fully migrated (see above); `/proc/net` and `thread-self` still use the legacy path.
- f2fs reads far more sectors than Linux for a cold `getdents` of a 10 000-entry directory and for `stat_cold`; its cold random 4 KiB miss costs about one NVMe read per page.
- Overlay on overlay is `EINVAL`.

## Code and tests

- Serve, dcache, path cache: [`servers/fscore/src/serve.rs`](../../servers/fscore/src/serve.rs); page cache: `filemap.rs`; mounts: `mountapi.rs`; synth: `synth.rs`.
- Suites: `fscore`-family runtests keys (`walk`, `proc`, `cdev`, `fsmod`, `ovlmod`, `fusemod`, `droptest`, `f2fsstress`, `systree`, `xfsro`, `xfsrecov`); see [../development/testing.md](../development/testing.md).

## See also

- [vfs.md](vfs.md), [filesystems.md](filesystems.md), [../kernel/modules.md](../kernel/modules.md), [../design/README.md](../design/README.md)
