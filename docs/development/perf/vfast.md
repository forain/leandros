# vfast: per-CPU routing memo for plain stat (lane vfaststat, vp3 of docs vfspath)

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
`/proc/lockstat`: `vfast mode M hit H miss X mismatch N fills F neg_fills G peek_nopc P`. The first mismatch logs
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

## Tests

`vfstest`: `vfast_tmpfs`, `vfast_f2fs` (pwrite size/mtime, chmod, create/unlink over a cached negative, rename, mkdir over a
negative) and `vfast_storm_f2fs`, `vfast_storm_mnt` (a child stats `<dir>/x` 30000 times while the parent mounts and unmounts
a tmpfs on `<dir>` 80 times, checking its own stat after every step). Run the lot with `--cmdline vfs.fast=2` and look for
`mismatch 0` in `grep ^vfast /proc/lockstat`.
