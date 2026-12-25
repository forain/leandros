# vfast: per-CPU routing memo for plain stat (lane vfaststat, vp3 of docs vfspath)

> **Historical numbers** (December 2026). The design description is current; the numbers are from that day.

`fscore::vfast` (servers/fscore/src/vfast.rs) remembers only the ROUTING decision of a plain `stat`/`lstat`/`statx` path:
normalised namespace path -> (port, `Serve`, volume-relative path <= 31 B, `st_dev`, ENOENT-definitive). The file state
comes from the `Serve`'s own per-CPU path cache through `Serve::stat_peek` (the `lc_get(PC_KEY)` that `walk_fast` already
does), so attribute changes need no new invalidation rule.

## Where it sits

* Hit: `kernel/src/syscall.rs::stat_fast` after `normalize_stack` and the `/proc` turn-away calls `vfs::op::vfast_stat`
  (cheap gates: devtmpfs pending, inotify armed, ORPHAN_DIRTY, orphans) and `fscore::vfast::lookup`.
* Fill: only `vfs::op::stat` (the plain chain: not /dev, not the tmpfs pool, `reaches_mount_table`, a served mount, the
  `Serve` answered from its path cache or a definitive walk). /proc, /sys, mqueue, RAMFS, legacy tmpfs, initrd, magic links
  never get there. Fill uses the generation read BEFORE the route was computed.
* Gates that stay in `stat_fast`: initial mount namespace, not chrooted, absolute or AT_FDCWD, path < 256 B, no trailing slash / `..` walk.

## Invalidation

`VFAST_GEN` (fscore::vfast::bump) is bumped after every writer of a routing input: `Registry::publish` (mount, umount,
remount, rename, set_flags, claim), `Serve::{register,unregister,set_prefix,set_ro,set_owner_only,set_direct}`, the alias
table and self binds (`mnt::{add,remove,set_flags}` through the ACTIVE/SELF_N stores), pivot_root (`OLD_ROOT_SET`), initrd base,
nested tmpfs mount count, devtmpfs coming on. An entry is usable only with `gen == VFAST_GEN`. `serve::unregister` removes the Serve from the registry first, bumps,
then `vfast::purge_port` (bounded spin, then scheduler yield) takes every CPU's busy flag in turn, so no hit is still using the `Serve` when it goes. A hit holds
its CPU's busy flag across `stat_peek` (kernel buffer only, no fault, no block).

## Knob

`vfs.fast=0|1|2` on the kernel command line (default 0 = off): 1 serves hits, 2 = verify: every hit is answered by the
general (message) path, the two return values and all stat bytes are compared; a difference counts only if it survives two
repeats and no routing input changed meanwhile (another task may change the tree between the two calls). Counters in
`/proc/lockstat`: `vfast mode M hit H miss X mismatch N fills F neg_fills G peek_nopc P open_hit O`. The first mismatch logs
`[vfast] MISMATCH <path>` on the serial console.

Limits of mode 2: the reference answer is the general path (`vfs::op::stat` -> `Serve::stat_direct`), which uses the SAME per-CPU
path cache (`lc_get(PC_KEY)`) as the hit. Mode 2 therefore verifies routing (port, relative path, `st_dev`, ENOENT-definitive,
gates) and not the file state held by the path cache; stale attributes there would pass both ways. The vfstest cases
(`vfast_*`) cover the file-state side.

Mode 0 costs one `mode()` load in `stat_fast` and `vfs::op::stat` (no `rel_of`, no fill, no generation read).

## Found on the way

* Latent pcache bug (fix active only with vfs.fast on): a never-expiring NEGATIVE path-cache entry was never filled, because `lookup_child_l` builds the
  credential for the filesystem call even when a cached dentry answers, and the fill rule tested `!lc.is_built()` afterwards.
  stat_missing therefore walked the dentry cache on every call. The test is now taken before the lookup (only the directory
  permission checks decide).
* pwrite through the `fscore::fast` path vs stale `stat` size/mtime (design risk 4): not reproducible. `vfstest vfast_tmpfs` and
  `vfast_f2fs` stat a file repeatedly, pwrite (extend, overwrite), stat again: size and mtime are current on both
  filesystems with the knob off and in verify mode.

## Open

`open`/`openat` of an existing file (`open_fast`) remembers the way to the mount in a table of its own (32 entries per CPU):
namespace path -> (port, backing path up to 96 bytes, ns-0 mount id), valid under the same `VFAST_GEN`. It is filled by
`vfs::op::open` after an open that worked, so every test about the path (reserved trees, alias table, bind mounts, mount flags,
RAMFS and initrd names, the mount table) has been passed; the tests that are not about the path (inotify, device cgroups, pending
/dev changes) run on every open. An open may sleep in the file system, so the table keeps no `Serve` pointer and nothing is called
with its busy flag held. What a hit saves: `alias::translate_plain` (lock, scan, one or two `Vec`s for a path on a tmpfs mount),
`reaches_mount_table` (two tree lookups for /home and /mnt) and `route_port`. `vfs.fast=2` compares every such open with the
general path. Not measured yet:

    scripts/perfab/perfab.sh --groups fs   # with FSROWS="stat_hot1 open_close1 open_close4", vfs.fast=0 against 1

## Before the default can be 1

Read again 2026-12-23: no writer of a routing input without a bump was found. Still to run: the suites `vfs mnt ns inotify memfsall romap`
with `--cmdline vfs.fast=2` on both architectures, then the perfab rows above. `runtests.py` reads the counters after every command
of such a run and fails it at the first `mismatch` that is not 0 (`vfast guard`); host scripts that boot VMs of their own are not
covered by that.

## Tests

`vfstest`: `vfast_tmpfs`, `vfast_f2fs` (pwrite size/mtime, chmod, create/unlink over a cached negative, rename, mkdir over a
negative) and `vfast_storm_f2fs`, `vfast_storm_mnt` (a child stats `<dir>/x` 30000 times while the parent mounts and unmounts
a tmpfs on `<dir>` 80 times, checking its own stat after every step). Run the lot with `--cmdline vfs.fast=2` and look for
`mismatch 0` in `grep ^vfast /proc/lockstat`.

## vp4 `vfastneg`: definitive ENOENT on the root mount, long keys, access

* `ENOENT`/`ENOTDIR`/`EACCES` from the root mount (`plen == 1`) is now definitive for a plain path (one that
  `reaches_mount_table`, not under /proc /sys /dev) when `vfs.fast` is on. The comment in `stat_common` ("the root's ENOENT is
  not final, `open` synthesises files") concerns names the VFS owns (/etc/mtab, /run, RAMFS, initrd, tmpfs roots, /dev);
  `reaches_mount_table` already excludes every one of them, so the kernel wrapper's fallbacks (`is_directory`, `VFS_OPEN`)
  could only answer ENOENT again. A redirect is not an errno and stays on the chain. With the knob off nothing changes.
* The memo's `REL_MAX` went from 31 to 63 bytes (the fscore path cache key `LC_NAME` stays 31: 63 grew the per-CPU entry and made the DEFAULT stat_hot_t1 3-16 % slower in perfab, so names over 31 bytes keep no cached negative): `/usr/lib/<arch>/libfoo.so` style
  PATH/lib probes now fit. No new invalidation scheme: negative entries are the existing `PC_NEG` entries (cgen/epoch) and
  the memo's ENOENT flag is covered by `VFAST_GEN`.
* `access`/`faccessat`: with the knob on, `sys_faccessat` first asks `stat_fast`: a definitive errno is the answer, and a
  hit with `F_OK` is 0. Other modes and misses take the unchanged general path. `vfs.fast=2` compares the general answer
  with the memo's refusal (`[vfast] MISMATCH access <path>`).
* Credentials: a negative is only ever put in the path cache when the walk needed no credential build (vp3), so a missing
  name below a 0700 directory stays `EACCES` for other uids even after root primed it.
* vfstest: `vfast_neg_{tmpfs,f2fs,root}` (stat/lstat/access of a missing name, then create / link / rename / symlink / mkdir
  / unlink, long names), `vfast_neg_perm_root`, `vfast_neg_storm_{f2fs,root}` (a child stat/access-loops while the parent
  creates and unlinks 1000 times: never ENOENT while the file exists).
