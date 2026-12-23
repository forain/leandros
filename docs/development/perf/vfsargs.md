# vfsargs: typed stat/close entries (lane vp2, 2026-12-12)

> **Historical numbers** (2026-12-12). [vfastopen](vfastopen.md) continues this work.

Base: lane/f2fshot f92b1454. x86_64 KVM, 4 vCPUs, `ec2bench fs CASE DIR 2` (2 s per row, > 1M iterations), median of
3 boots, ns/op. tmpfs = `mount -t tmpfs /mnt/t` (a hidden memfs instance behind an ns-0 alias), f2fs = /home.

## What changed

* `stat`/`lstat`/`fstatat` (kernel `stat_fast`): the user path is copied once into a 256 B stack buffer, normalised
  there (`normalize_stack`, root/cwd borrowed through `sched::with_fs_borrowed`, no `Arc` clone, no `Vec`), run through
  `alias::translate` (the tmpfs mount alias) and handed to `vfs::op::stat`. Anything unusual (jail, mount namespace,
  /proc, relative path with a dirfd, path >= 255 B, reserved trees) returns `None` and the old chain runs unchanged.
* `vfs::op::stat`: gates that mirror every special branch of `handle_as`/`dispatch`/`rewrite_one`/`stat_common_inner`
  (devtmpfs pending, inotify armed, ORPHAN_DIRTY, /dev, tmpfs pool paths, RAMFS/initrd names, `mount_only_path` or a
  path strictly below the pseudo directories /mnt and /home), one `route_port` lookup (its `dev` is st_dev, no second
  registry lookup), then `Serve::stat_direct` (path cache walk, `write_stat` into the kernel buffer). The definitive
  ENOENT/ENOTDIR/EACCES rule of `stat_common` (route plen > 1, not /proc /sys /dev) is kept; other errors and link
  redirects fall back to the message chain.
* `vfs::op::close`: `handle_close` without the `Message` (armed inotify keeps the message chain).
* Not done: typed `vfs::op::open` (open_close_t1 stays ~1.75-1.9 us). `handle_open` + `mount_open` + the fd install tail
  (callctx `fd_note_mnt` for aliased mounts, O_PATH/tmpfile/devnode/fifo returns) need the vp5 `finish_mounted_open`
  factoring; a gate-only copy of it was judged too risky for this lane.

## Result (ns/op, base median -> new median)

| row | tmpfs | f2fs |
|---|---|---|
| stat_hot_t1 | 1226 -> 492 | 1182 -> 513 |
| stat_hot_t4 | 1644 -> 769 | 1434 -> 682 |
| stat_missing | 1645 -> 766 | 1376 -> 771 |
| open_close_t1 | 2036 -> 1776 | 2079 -> 1966 |
| open_close_t4 | 4308 -> 3079 | 4646 -> 4928 (noise 4500-5300) |
| getppid | 92.8 -> 87.9 | |

Linux (perfab) stat_hot_t1 741/790: the guest is now 0.66-0.65x Linux time. The first attempt (only the kernel half) did
nothing: `mount_only_path` is false for every path under /mnt and /home (both are RAMFS pseudo directories), and the
tmpfs mount is an alias, so both needed their own gate (`reaches_mount_table`, alias translation in `stat_fast`).
