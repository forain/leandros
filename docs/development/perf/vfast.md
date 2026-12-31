# Fast stat and open paths

A plain `stat`, `open` or `close` of a file on a mounted file system does not go through a VFS message. The kernel calls typed entries of the VFS, which call the file system's `Serve` directly. These typed paths are on by default. On top of them a per-CPU routing memo (`fscore::vfast`) can remember which mount a path belongs to; it is off by default (`vfs.fast=0`) until the verify runs below have been done.

## What the typed paths do

| Call | Kernel entry | VFS entry | Falls back to the general path for |
|---|---|---|---|
| `stat`, `lstat`, `fstatat`, `statx` | `stat_fast` in `kernel/src/syscall.rs` | `vfs::op::stat`, then `Serve::stat_direct` | a chroot or a mount namespace other than the first, a path relative to a descriptor, a path of 255 bytes or more, a trailing slash or a `..` walk, `/proc` `/sys` `/dev`, the tmpfs pool, RAMFS and initrd names, armed inotify, pending `/dev` changes, link redirects |
| `open`, `openat` | `open_fast` | `vfs::op::open`, then `Serve::open_direct` | all of the above, and: any flag other than the access mode, `O_CLOEXEC`, `O_NOFOLLOW`, `O_DIRECTORY`, `O_NONBLOCK`, `O_NOCTTY`, `O_APPEND`, `O_LARGEFILE`; anything that is not an existing regular file or directory; armed fanotify and device hooks of a cgroup; every error |
| `close` | | `vfs::op::close` | armed inotify |

The path is copied once into a 256-byte buffer on the stack and normalised there (`normalize_stack`). A fall-back happens before any side effect, and the general path then does the whole call. Permission checks are the ones `stat_direct` and `open_direct` already make.

`ENOENT`, `ENOTDIR` and `EACCES` from a mount below `/` are final: the kernel returns them without trying other ways to resolve the path. Other errors take the general path.

An open takes its slot in the table of open file descriptions from the shard of its CPU (8 shards with a lock each, `servers/vfs/src/ofd.rs`), and `Serve.files` has 8 shards as well, so threads that open files at the same time do not share one lock.

## The routing memo (`vfs.fast=1`)

The memo remembers only the routing decision, never the state of a file.

- **stat**: normalised path → (port, `Serve`, path inside the volume up to 63 bytes, `st_dev`, whether `ENOENT` is final). The attributes come from the `Serve`'s own per-CPU path cache through `Serve::stat_peek`, so a change of attributes needs no new invalidation rule. Only `vfs::op::stat` fills the memo, after the path has passed every test of the general path.
- **open**: normalised path → (port, backing path up to 96 bytes, mount id), 32 entries for each CPU, filled by `vfs::op::open` after an open that worked. A hit skips the alias table, the mount-table test and the route lookup. The tests that are not about the path (inotify, device hooks, pending `/dev` changes) run on every open.
- **Missing names**: with the memo on, `ENOENT`, `ENOTDIR` and `EACCES` from the root file system are final too for a path that reaches the mount table, and `access` and `faccessat` ask `stat_fast` first (a final errno is the answer, and a hit with `F_OK` is 0). A negative entry is cached only when the walk needed no credential, so a missing name below a directory with mode 0700 stays `EACCES` for other users. The path cache keeps names up to 31 bytes (`LC_NAME`); a longer name has no cached negative, because a wider entry made the default `stat_hot_t1` 3 to 16% slower.

**Invalidation.** One generation counter, `VFAST_GEN`, is bumped after every change of something a route depends on: the mount registry (mount, umount, remount, rename, flags), the `Serve` settings (register, unregister, prefix, read-only, owner-only, direct), the alias table and self binds, `pivot_root`, the initrd base, the count of nested tmpfs mounts, and devtmpfs coming up. An entry is used only if its generation is the current one; a fill uses the generation read before the route was computed. `Serve::unregister` removes the `Serve` from the registry, bumps, and then `vfast::purge_port` takes the busy flag of every CPU in turn, so no hit still uses the `Serve` when it goes. A stat hit holds its CPU's busy flag across `stat_peek`, which touches kernel memory only. An open can sleep in the file system, so the open memo keeps no `Serve` pointer.

Opens below `/dev` have a memo of their own (`vfast::dev_open`) that does not depend on `vfs.fast`; see [devtmpfs](../../design/devtmpfs.md).

## Switches and counters

| Option | Default | Meaning |
|---|---|---|
| `vfs.fastopen=` | `1` | `0` turns the typed open off |
| `vfs.fast=` | `0` | `1` serves hits from the memo. `2` (verify) also answers every hit through the general path and compares the return values and all stat bytes, or for an open the kind of file, mount, flags and `fstat` bytes. A difference counts only if it survives two repeats while no routing input changed. |

With `vfs.fast=0` the memo costs one load in `stat_fast` and in `vfs::op::stat`.

`grep ^vfast /proc/lockstat` prints `vfast mode M hit H miss X mismatch N fills F neg_fills G peek_nopc P open_hit O`. The first mismatch also logs `[vfast] MISMATCH <path>`, `[vfast] OPEN MISMATCH <path>` or `[vfast] MISMATCH access <path>` on the serial console.

Verify mode compares routing, not file state: its reference answer uses the same per-CPU path cache as the hit, so stale attributes there would pass. The `vfast_*` cases of `vfstest` cover the file state.

## Tests

`vfstest` has the cases `vfast_tmpfs` and `vfast_f2fs` (size and mtime after `pwrite`, `chmod`, create and unlink over a cached negative, rename, `mkdir` over a negative), `vfast_storm_f2fs` and `vfast_storm_mnt` (a child stats a name 30000 times while the parent mounts and unmounts a tmpfs on its directory 80 times), `vfast_neg_tmpfs`, `vfast_neg_f2fs`, `vfast_neg_root`, `vfast_neg_perm_root`, `vfast_neg_storm_f2fs` and `vfast_neg_storm_root` (a missing name through create, link, rename, symlink, `mkdir` and unlink; never `ENOENT` while the file exists), and `vfast_open_*` and `vfast_perm_*`.

`runtests.py` reads the counters after every command of a run with `--cmdline vfs.fast=2` and fails the run at the first `mismatch` that is not 0. Host scripts that boot their own VMs are not covered by that.

## Before the default can be 1

1. Run the suites `vfs mnt ns inotify memfsall romap` with `--cmdline vfs.fast=2` on both architectures.
2. Measure `FSROWS="stat_hot1 open_close1 open_close4" scripts/perfab/perfab.sh --groups fs --reps 5 all` with `PERFAB_L_CMDLINE=vfs.fast=0` against `vfs.fast=1`.

A reading of the code on 2026-12-23 found no change of a routing input without a bump.

## What the typed paths bought

Measured 2026-12-12 in an x86_64 KVM guest with 4 vCPUs (`ec2bench fs ROW DIR 2`, median of 3, ns for each operation, busy host). The typed stat has no switch; its effect is the difference between the build before it and the build with it. The typed open is `vfs.fastopen=0` against `1` on one kernel.

| Row | tmpfs | f2fs |
|---|---|---|
| `stat_hot_t1`, typed stat | 1226 → 492 | 1182 → 513 |
| `stat_hot_t4`, typed stat | 1644 → 769 | 1434 → 682 |
| `stat_missing_t1`, typed stat | 1645 → 766 | 1376 → 771 |
| `open_close_t1`, typed open | 1843 → 1232 | 2044 → 1579 |
| `open_close_t4`, typed open | 4111 → 3038 | no change outside the noise |

`vfs.fast=1` has not been measured. What is left in `open_close_t4` is the f2fs mount lock and the one lock of a memfs mount; see the slow spots in [File-system baseline](fs-baseline.md#known-slow-spots).
