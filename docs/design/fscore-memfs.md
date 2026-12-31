# fscore design: memfs, tmpfs on the shared layer

[`servers/memfs`](../../servers/memfs) is tmpfs as an ordinary fscore file system: `MemFs` implements the four traits, [`Serve`](fscore-serve.md) walks and checks, and the file data lives in the [shared page cache](fscore-filemap.md). Every `mount -t tmpfs` and `/dev` are memfs. The trees that exist from boot (`/tmp`, `/dev/shm`, `/run`) and `memfd_create` are still on the older pool in the VFS by default and move to memfs with a command-line option each. The overview of the layer is [fscore](../servers/fscore.md); what tmpfs looks like to a user is in [VFS](../servers/vfs.md).

Related records: [mount API](fscore-mount.md), [synthetic trees](fscore-synth.md), [/proc](fscore-procfs.md), [/dev on memfs](devtmpfs.md).

## Options

| Kernel command line | Default | Meaning |
|---|---|---|
| `tmpfs.memfs=` | `1` | `0` or `off`: tmpfs mounts use the pool in the VFS again |
| `tmpfs.builtin=` | none | `all`, or a list of `tmp`, `shm`, `run`: these trees are memfs instances from boot |
| `memfd.memfs=` | `0` | `1`: `memfd_create` makes its file on an internal memfs instance. `/proc/kobjcount` shows `memfd_memfs` (which one is in use) and `memfd_fallbacks` (memfds that went to the pool because memfs made no file) |
| `mm.shmmax_mb=` | none | limit of shared memory; counts memfds and the built-in trees on memfs too. A mounted tmpfs has only its own `size=` |

Mount options (the table `fscore::mountapi::TMPFS`; an unknown key or a bad value is `EINVAL` as on Linux, where the pool ignored them): `size=` (bytes with k/m/g, or N%, not capped at 100), `nr_blocks=`, `nr_inodes=`, `mode=`, `uid=`, `gid=`. `huge=`, `mpol=`, `inode32`, `inode64` and `noswap` are accepted and ignored. The defaults for `size` and `nr_inodes` are half of RAM in pages; `0` is unlimited.

## Why

The old tmpfs is a pool of path-named slots inside the VFS (`servers/vfs/src/tmppool.rs`) with rules of its own for everything. As a file system on fscore, tmpfs gets the same walk, permission, ACL, xattr and rename rules as every other mount, mappings that share the page-cache frames with `read` and `write`, limits per mount and a superblock per mount.

The cost was known at the start: every name operation goes through the generic walk and a trait call, so create and unlink are slower than on the pool, while cached `stat` and the data path are faster. The data path was then brought to the pool's level by removing page pins from cached reads and writes (see [page cache](fscore-filemap.md#read)); a cached 4 KiB read went from 4.8 to about 0.9 microseconds.

## Design

- **Inodes.** A map from serial to node. Serials start at 1, come from a 64-bit counter and are never used again. The page cache keys files by 40 bits of inode number, so a regular file whose serial would reach 2^40 gets `ENOSPC`. A directory keeps a name map and an insertion-order map: the readdir cookie is the sequence number and is stable across renames and unlinks.
- **Data.** `WritePolicy::Memory`: a write fills pages, marks them dirty, and nothing writes them back or reclaims them. A hole reads zeros and costs nothing: a 20 GiB file with one written page is one page. Memfs pages count neither toward the cache cap nor as dirty for the write-back limits, since no write-back can clean them.
- **Space.** The charged pages of an inode are disjoint extents (`Ext`), so `fallocate` of any range is one extent operation with no loop per page under the lock. `size=` and `nr_inodes=` are enforced: a write that does not fit is cut at the limit and the next one is `ENOSPC`; `fallocate` is all or nothing. Truncate, punch and the last close of an unlinked file give pages back. Names, symlink targets and xattrs have a separate budget of `nr_inodes` times 1024 bytes, like Linux; `user.*` xattrs are limited to 128 KiB per inode.
- **A store through a mapping is charged.** The first store into a page goes through `FastFs::page_mkwrite` to `MemFs::page_mkwrite`, which charges the page; without room, or past the end, it is `SIGBUS`. `st_blocks` and `SEEK_DATA` count charged pages.
- **Lifetime.** `open` counts handles and the mapping registry counts mappings; a node with link count 0 is freed, and its pages dropped, when the last handle and mapping go.
- **Locks.** Writes, size changes, punch and fallocate of one inode serialise on `Node::io`. A write copies from user memory under that lock with faults off: an absent source page ends the copy and the next bytes go through a stack buffer filled with no lock held. A write does not wait under the lock for a page that another task fills either. The reason is the same in both cases: sleeping under the inode's lock stalls every other user of the file.
- **Read-only.** A read-only memfs refuses every change with `EROFS` in the trait layer, through every mount of it.

What memfs implements beyond plain files:

| Feature | Notes |
|---|---|
| xattrs, POSIX ACLs | per inode by namespace and name; `create` inherits the parent's default ACL; who may set which namespace is decided in `serve/mutate.rs` |
| `renameat2` | `NOREPLACE`, `EXCHANGE` (also directory with non-directory), `WHITEOUT`; a directory below itself is `EINVAL` |
| special files | FIFOs, sockets, device nodes and whiteouts through `VFS_MKNOD`; a unix socket can bind to a memfs path. A FIFO whose serial is 2^32 or more answers `ENXIO` on open (the FIFO id has 32 bits) |
| `fallocate` | modes 0, `KEEP_SIZE` and `PUNCH_HOLE\|KEEP_SIZE`; a punch drops whole pages, zeroes the partial edges and unmaps the pages from mappings. Others are `EOPNOTSUPP`, as on Linux's tmpfs |
| `O_TMPFILE` | generic in `Serve` (`open_tmpfile`): the descriptor reads as `<dir>/#tmpfile:<ino> (deleted)`, and `linkat` with `AT_EMPTY_PATH` or through `/proc/self/fd/N` names the inode. A file system whose `create` refuses it answers `EOPNOTSUPP` |
| set-group-ID directories | pass their group, and the bit for directories, to children (`Cx::strip_sgid` is Linux's `mode_strip_sgid`) |

## One hidden superblock per mount

Every tmpfs mount, by `mount(2)` in any mount namespace or by `fsopen`/`fsmount`, creates a superblock entry (`mnt::sb_create("tmpfs", memfs_server::sb_destroy)`) and mounts a `MemFs` at a hidden root `/.leandros-sb/tmpfs/<n>`, which is then shown at the mount point as an alias.

- **Why hidden.** The first version registered the volume directly at its path. A copy of a mount namespace then followed the parent's later unmount instead of keeping its own mount. With a superblock that namespace copies hold references to, each keeps its instance, and the last reference unmounts it.
- Mounts under the hidden root are left out of `/proc/mounts` and mountinfo, and no user path below `/.leandros-sb` resolves.
- The anonymous device of the superblock entry is the mount's `st_dev`.
- **Unmount.** The last mount of an instance is `EBUSY` without `MNT_DETACH` while a file is open or a mapping pins an inode. A tmpfs is also `EBUSY` while a task of the same mount namespace has its working directory or root inside, whatever other mounts the instance has; a working directory set before the mount was made lies below it and does not count. `MNT_DETACH` removes the path at once and keeps the instance until the last handle and mapping go. `MNT_FORCE` changes nothing.
- **Remount.** Read-only with writers open is `EBUSY`. `size=` and `nr_inodes=` below current use, or a limit on an unlimited mount, are `EINVAL` as on Linux. `nodev` and `noexec` are refreshed.

## Anonymous files (memfd on memfs)

With `memfd.memfs=1` a memfd is an `O_TMPFILE` inode of one internal instance at `/.leandros-sb/memfd`, addressed by its descriptor alone. On any failure `memfd_create` falls back to the pool and counts it.

- **No path walk.** `memfd_create` makes the inode directly (`vfs::memfd_open`, `FastFs::memfd_open`) with name and seals set as it is made. The instance is never unmounted, so it is found without a lock or a count.
- **Seals** live in the node: write (`EPERM` under `WRITE` or `FUTURE_WRITE`, growth under `GROW`), size changes, `page_mkwrite` (`SIGBUS` under `WRITE`) and a shared writable `mmap` (`EPERM`). `F_SEAL_WRITE` with a live writable mapping is `EBUSY`. fallocate and hole punching obey them too.
- **Exe pin.** For exec of a memfd the pin is a second open-file slot (`Serve::dup_file`); `fexecve`, `execve("/proc/self/fd/N")` and `/proc/self/exe` open again through it.
- **Name.** A mapped memfd shows as `/memfd:<name> (deleted)`; the name is read from the inode when `/proc/<pid>/maps` asks. `MADV_REMOVE` punches a hole.

### Why memfd is not on memfs by default

A memfd on the pool gets raw frames installed at map time. On memfs each page is inserted into the page cache, charged and marked dirty, which at first made create, map and first touch about 1.9 times slower. The rule is that a default must not make anything slower, so the pool stayed. What has been done to close the gap:

- A fault of a shared mapping that misses the cache only fills the cache (`FastFs::fault_fill`, `filemap::populate`); it used to read its window twice through buffers.
- A shared mapping of a memfd notes when it is made how many pages a fault wants. A fault takes the faulting page and its neighbours as one run, 32 pages, for reads and writes: one cache lookup, one question to memfs (`FastFs::pages_wnear`), one dirty mark, and the page-table entries written as one run. If the faulting page itself is refused (seal, read-only, truncated, no space), nothing is mapped and the single-page path gives the reason.
- The whole window of a memfd write fault is charged at once, so `st_blocks` and `SEEK_DATA` of a memfd show the window as data, as large folios do on Linux. **Files with a name are charged by the page**: only the faulting page is charged and neighbours become writable at once only when they are charged already, because on a named sparse file the window would otherwise turn into data.
- A store to pages that are all dirty already does not ask memfs again. This rests on "a dirty page of a memfd is charged", so a punched hole gives its charge back before its pages leave the cache.
- The kernel's registration of a mapped memfd outlives its last mapping while the memfd is open (at most 1024 without a mapping), so the next `mmap` finds it.
- On aarch64 the zero pages of a memory file are taken and zeroed one at a time; on x86_64 one long run is faster and stays (`PageStore::zero_singly`).

To change the default: run suite `memfsall`, then `/bin/memfdbench` with `memfd.memfs=0` and `=1` on the same build, on both architectures. Create, map and fault, and the `wl_shm` pattern, must not be slower. The suite `memfdmemfs` always boots with the value that is not the default.

## Built-in trees

With `tmpfs.builtin=` each named tree gets a memfs instance at boot, before any program, as an alias mount over the pool's root; `/run/user` is then a directory of `/run`. The mount tables show the instance only. `mount -t tmpfs` onto such a tree still only sets its flags. The default is off until the option has been through the full test run.

## What stays on the pool

- By default: memfds and the built-in trees.
- Always: dma-buf exports and the kernel's own unnamed files. These use the pool as a table of open files only, slots without a name that are found by descriptor. A table of their own would be the same code again.
- With both options on, nothing that a program names is in the pool. What then goes away with the defaults is the name index of `tmppool.rs`, not the slots.

## Limits

- No quota, no huge pages, no swap; `noswap` has nothing to act on.
- `drop_caches` leaves the names and attributes of a tmpfs in the cache, as Linux does; a shortage of memory frees them.

## Tests

- `/bin/memfstest` (suite `memfs`; with `tmpfs.memfs=0` on the command line only the generic cases run): files, links, 255 and 256 byte names, special files, the rename flags, mapping coherence, 33000 files in one directory, a 20 GiB sparse file with `SEEK_DATA`/`SEEK_HOLE`, xattr namespaces and budget, ACL inheritance, exact `ENOSPC` with `size=1m`, unlinked-but-open, `nr_inodes=16`, option parsing, punch and fallocate charging, the unmount busy cases, chown against a chmod of the old owner. `memfstest bench` times the name and data paths.
- `/bin/memfdtest` (suite `memfd`; `memfdmemfs` with the other value of `memfd.memfs`), `/bin/memfdbench`.
- Suite `memfsall`: memfstest, memfdtest, shmtest, scmtest, fpostest and mnttest in one boot with `memfd.memfs=1 tmpfs.builtin=all`.
- `mnttest`: `tfs_copy_keeps_instance`, `tfs_no_reuse_after_umount`, `tfs_mkdir_root_eexist`, `tfs_rmdir_root_ebusy`, `tfs_opath_devnode`; `vfstest fsctx_many_live`.
- Fault injection: `/proc/sys/vm/failnth` sites `uaccess` and `pgbusy` with `mm.failinj=1` (suite `oomfail`).
