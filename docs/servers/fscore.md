# fscore: the shared file-system layer

[`servers/fscore`](../../servers/fscore) is the one implementation of what is the same for every file system: the path walk, permission checks, the name and inode caches, the page cache and file mappings, the mount API and the type registry. A file system supplies only what is its own (a disk format, a network protocol, a synthetic tree) through four traits (`SuperOps`, `InodeOps`, `FileOps`, `AddressSpaceOps`) and is wrapped in a `Serve`, the request handler of one mount. Every file system the system mounts runs on it.

## Overview

| File system | Crate | Notes |
|---|---|---|
| f2fs | [`servers/f2fs`](../../servers/f2fs) | [f2fs.md](f2fs.md) |
| xfs | [`servers/xfs`](../../servers/xfs) | [filesystems.md](filesystems.md#xfs) |
| vfat, exfat | [`servers/fat`](../../servers/fat) | [filesystems.md](filesystems.md#fat) |
| ext4, ext3, ext2 | [`servers/ext4`](../../servers/ext4) | [filesystems.md](filesystems.md#ext4-ext3-ext2) |
| FUSE | [`servers/fuse`](../../servers/fuse) | remote: attributes expire, permissions are the daemon's; [filesystems.md](filesystems.md#fuse) |
| nfs, nfs4 | [`servers/nfs`](../../servers/nfs) | remote; [nfs.md](nfs.md) |
| overlay | [`servers/overlay`](../../servers/overlay) | stacks other mounts; [design](../design/overlay.md) |
| tmpfs, `/dev` | [`servers/memfs`](../../servers/memfs) | one superblock per mount; [vfs.md](vfs.md#tmpfs) |
| `/proc` | [`servers/procfs`](../../servers/procfs) on `fscore::synth` | [vfs.md](vfs.md#proc) |
| `/sys` | [`servers/sysfs`](../../servers/sysfs) on `fscore::synth` | [vfs.md](vfs.md#synthetic-sys) |

The design records, with the reasons and measurements, are in [`docs/design/`](../design/README.md): [`fscore-serve`](../design/fscore-serve.md), [`fscore-mount`](../design/fscore-mount.md), [`fscore-memfs`](../design/fscore-memfs.md), [`fscore-synth`](../design/fscore-synth.md), [`fscore-procfs`](../design/fscore-procfs.md), [`fscore-filemap`](../design/fscore-filemap.md), [`fs-range-ops`](../design/fs-range-ops.md), [`fs-module-abi`](../design/fs-module-abi.md), [`devtmpfs`](../design/devtmpfs.md), [`overlay`](../design/overlay.md). Cache shrinking is in [memory](../kernel/memory.md#shrinkers-and-drop_caches).

## How it works

### `Serve`: one handler per mount

`Serve::handle` answers every request of a mount: it walks the path, checks permissions, consults the caches, then calls the file system's trait method. Where it can, the kernel calls into the mount directly instead of sending a message (`open`, `close`, `stat`, page-cache reads).

- **Walk.** Per component: `ENOTDIR`, search permission (ACL aware, before existence is revealed, so `EACCES` precedes `ENOENT`), name length, lookup, symlink. Relative symlinks are followed inside the volume (40 links). An absolute target, or `..` above the volume root, ends the walk with a redirect; the VFS continues at the right mount (up to 8 redirects per call). A chroot inside the volume stops `..` at the jail.
- **Name cache.** 1024 buckets of 8 entries, positive and negative, with a lifetime per entry (for ever on local file systems, short on remote ones). A file system invalidates what a change touched (`inval_entry`, `inval_inode`), never everything. An entry holds the generation of its inode, so a number that went to another file is looked up again.
- **Pinned inodes.** A file system that reuses inode numbers implements `pin_inode`/`unpin_inode`. `Serve` holds the pin around every change that names an inode by the number a walk found: a number that belongs to another file by now is `ESTALE` and the path is walked once more, as on Linux. f2fs, ext4 and xfs do this.
- **Changes check the inode they were allowed on.** `chmod`, `chown`, times and xattr changes are made only while the inode still has the owner and mode the caller's rights were checked with.
- **Per-CPU path cache.** The result of a whole walk, hit or `ENOENT`, is cached per CPU and validated by generation counters, so a repeated `open` or `stat` of one path skips the walk (`fscore.pcache=`).
- **Walk memo.** A mount with a short lifetime (`/proc`: 20 ms) remembers the walk of a path for the same caller.
- **Lazy credentials.** The caller's credentials are built only when a check needs them.
- **Set-id bits and file capabilities.** `Serve::kill_priv` runs before every write, truncate, `fallocate` and `O_TRUNC` open: it removes `security.capability`, and the set-id bits unless the caller has `CAP_FSETID`. A chown does both.
- **Write-back errors** are recorded per file and per mount; `fsync` and `syncfs` report each once per open file, as on Linux.

### Page cache, mappings, `O_DIRECT`

`fscore::filemap` is the shared page cache. A file system implements `AddressSpaceOps` and gets `read`, `write`, mapping faults, write-back, read-ahead (a window that doubles up to 1 MiB), `fsync`/`msync` error reporting and `SEEK_DATA`/`SEEK_HOLE`. A writable `MAP_SHARED` mapping is a real shared mapping; one that cannot be shared fails instead of becoming a private copy. `O_DIRECT` follows Linux's alignment rule. Range operations (`fallocate`, `copy_file_range`, `FICLONE`, `FIDEDUPERANGE`, `FIEMAP`, `chattr +i/+a`) are implemented once, with hooks per file system: [range operations](../design/fs-range-ops.md).

A page-cache key is 24 bits of superblock id over 40 bits of inode number. Ids are reused after about 16.7 million mounts, never while a mount, one of the last 1024 mounts, or a cached or mapped file still has the id (`fscore::sbid`).

### Mount API

`mount(2)`, `fsopen`/`fsconfig`/`fsmount`/`fspick`, `move_mount`, `open_tree` and `mount_setattr` share one configuration and mount path ([`mountapi.rs`](../../servers/fscore/src/mountapi.rs)). Types live in a registry (`fstype`): a type has a parameter table, flags (`REQUIRES_DEV`, `USERNS_MOUNT`, `RDONLY_ONLY`) and a `get_tree`. An unknown type is `ENODEV`. A device or path given with `fsconfig` is resolved and pinned at that moment. Disk file systems, NFS and devtmpfs can be mounted inside a mount namespace too; a further mount of a mounted volume, in any namespace, shares its superblock. What mounts look like to programs is in [vfs.md](vfs.md#mounts-and-their-flags).

### Synthetic trees (`fscore::synth`)

A synthetic file system is a tree of attributes and providers declared in tables. `/sys` and `/proc` are such trees ([`synth.rs`](../../servers/fscore/src/synth.rs)).

- Registries push change events into the tree; the tree does not poll.
- A node can carry a **gate** that is evaluated once at open and kept in the handle: `/proc/<pid>/environ`, `maps` and `smaps` run Linux's ptrace-read check there, and a `/proc/sys` write checks privilege.
- Reads go by handle: the chunks of one descriptor's read come from one snapshot.
- `Spec::live(open, read, write)` is a file whose contents stay where they are (`/proc/<pid>/mem`): `open` checks the right and returns what the handle keeps; the data moves in pieces of at most a page, and nothing is kept between them.
- Inode numbers are a hash of the canonical path, so `stat` and `readdir` agree.

### Shrinkers and `drop_caches`

`mm::shrink` is a registry of shrinkers ordered by level: 0 names and inodes, 1 page cache, 2 file-system metadata, 3 block layer. `echo N > /proc/sys/vm/drop_caches` runs them synchronously, so a measurement after it really starts cold; the names of a tmpfs are left alone, as on Linux. With `mm.kshrink=1` (off by default) the thread `kshrink` also runs the name and metadata levels when memory stays short after page-cache reclaim, at most every ten seconds. Counters are in `/proc/leandros_shrink`. Suite `droptest`.

### Filesystem modules

`F2FS_FS`, `XFS_FS`, `FAT_FS`, `EXT4_FS`, `FUSE_FS` and `OVERLAY_FS` are `tristate` (default `y`). With `=m` the module is the same server crate behind a versioned table of functions; `mount -t X` loads it through its `fs X` alias, `rmmod` is refused while it is mounted, and `modules.blacklist=` makes the mount `ENODEV`. A cache hit never enters the module. The boundary is described in [fs-module-abi](../design/fs-module-abi.md), building and loading in [modules](../kernel/modules.md).

## Kernel command-line knobs

| Knob | Default | Meaning |
|---|---|---|
| `fscore.pcache=` | `1` | per-CPU path cache: `0` off, `verify` re-walks every hit and logs `[pcache] MISMATCH` |
| `fscore.fillg=` | `1` | `0` turns off the guards that stop a racing lookup from caching a stale entry |
| `fscore.pattr=` | `1` | changes of names return the parent's new attributes, which replace the cached ones; `0` drops and re-fetches, `2` compares |
| `fscore.onecopy=` | `0` | overwriting cached pages: `1` copies straight into the pinned page, `2` under the page-cache lock |
| `fscore.readpin=` | `0` | large cached reads copy from pinned pages: `1` all files, `2` files in memory only |
| `fscore.fs=` | | no effect: every file system runs on fscore. xfs still parses the word (and the mount option `fscore=0\|1`), f2fs logs it |
| `vfs.fastopen=` | `1` | typed kernel open and cheaper close ([vfast](../development/perf/vfast.md#what-the-typed-paths-do)) |
| `vfs.fast=` | `0` | `1` enables per-CPU stat and open routing memos, `2` verifies them |
| `vfs.mnttree=` | `0` | `1`: init and everything it starts run in a mount namespace with a real mount tree ([namespaces](../kernel/namespaces.md#mount-namespaces)) |
| `vfs.bindid=` | `0` | `1`: a bind mount without `MS_REC` names its volume instead of a path |
| `vfs.cwdref=1` | off | tasks hold their working and root directory open, so a lazily unmounted mount lives while a task is in it |
| `vfs.inotify=0` | on | no inotify or fanotify events ([vfs.md](vfs.md#inotify)) |
| `tmpfs.memfs=`, `tmpfs.builtin=`, `memfd.memfs=` | `1`, none, `0` | see [tmpfs](vfs.md#tmpfs) |
| `mm.kshrink=1` | off | shrink names and metadata under memory pressure |
| `ovl.stage=N` | | not a user knob: the token the kernel passes to the overlay module |

Knobs of single file systems: [f2fs](f2fs.md#kernel-command-line-knobs), [the others](filesystems.md#kernel-command-line-knobs).

## Limits

- The VFS has a tmpfs pool of its own beside memfs: it serves the built-in roots and memfds by default ([vfs.md](vfs.md#tmpfs)).
- Parts of `/proc` are still generated by the VFS instead of the synthetic tree ([vfs.md](vfs.md#proc)).
- Overlay on overlay is limited to two levels.

## Code and tests

- [`serve.rs`](../../servers/fscore/src/serve.rs) and `serve/` (handler, caches), [`filemap.rs`](../../servers/fscore/src/filemap.rs) (page cache), `mountapi.rs`, `registry.rs` (mount table), `synth.rs`, `range.rs`, `stack.rs` (stacking for overlay), `traits.rs`.
- Host: `cargo test -p fscore --target x86_64-unknown-linux-gnu`.
- Suites: `proc`, `systree`, `cdev`, `droptest`, `mountopt`, `fsabi`, `fsmod`, `ovlmod`, `fusemod`, `f2fsstress`, `xfsro`, `xfsrecov`; see [testing](../development/testing.md).
