# colddrop: drop_caches that makes reads cold (2026-12-12, lane colddrop)

Full diagnosis and protocol: the orchestration design `colddrop.md` (artifacts/orch/designs). What landed:

* `mm/src/shrink.rs`: shrinker registry (fixed-size, `register`/`unregister`, `shrink_all(level, reason, want)`), order
  0 dentry/inode, 1 page cache, 2 fs metadata, 3 block layer. Built-in `pagecache` shrinker. Counters rendered by
  `/proc/leandros_shrink`; minimal `/proc/vmstat`.
* `servers/vfs`: `do_drop_caches` is `shrink_all`; shrinkers `serve_names` (order 0, `Serve::shrink_names`: bump
  ns_gen, free dc/ic/walk_memo; FileTab, inotify and mounts untouched; IEnt is a copy of fs attributes, the filesystems
  are write-through, so nothing unwritten lives there) and `fs_meta` (order 2, `SuperOps::drop_block_caches_counted`,
  default calls `drop_block_caches`, xfs overrides with counts).
* `servers/f2fs`: `f2fs_cache` shrinker (registered at first mount) drops the clean slots of every mount's BlockCache
  synchronously under `lock_mounts()` and counts dropped/kept. The `F2FS_DROP_CLEAN` flag remains only behind
  `/proc/f2fsdropcache`. f2fs mounts run on the legacy server, so the shrinker walks `F2FS_MOUNTS`, not Serve.
* `drivers/blkdev`: `raw_read`, `raw_read_batch`, `raw_write` account in `/proc/diskstats` (and `note_block_read`).
* Readahead (separate commit): f2fs `pc_fill` uses `ra_window_read` for read(2) misses (`ra_window` for faults);
  `ra_window_read` fetches a non-sequential miss at a non-zero offset as is (Linux random read), no window growth.
* Deviation from the design test (a): level 1 alone leaves data blocks in the f2fs BlockCache / xfs RoBlk, so droptest
  asserts the cold re-read after drop 3 and reports the drop-1 sectors informationally.

Test: `userland/droptest` + `.claude/skills/run-leandros/droptest.py` (suite `droptest`; f2fs on the rw root, xfs on
the `xs` fixture read-only).
