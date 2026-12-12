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

## Measured (perfab fs rows, x86_64 KVM, 3 reps, 2026-12-12, noisy host)
Before the readahead commit (drop fixes only) / after. L = LeandrOS, A = Linux; sectors = read-sector delta of the cold part.
* xfs (all rows, before the fix L showed 0 sectors): stat_cold 2216 / 2216, getdents_10k 552 / 536, seqread_cold
  524288 / 524312, mmap_fault_cold 131072 / 131072, randread_4k_cold 215968 / 442368 (L / A).
* f2fs: stat_cold 16152 / 16448, seqread_cold 524304 / 524992, mmap_fault_cold 131088 / 131392 (L / A). getdents_10k
  L 80952 vs A 1152: f2fs reads the whole 10k directory chain (`f2fs.mra` batching), open (stat_cold L 67 us vs A 14-20 us).
* f2fs randread_4k_cold sectors L / A: 148k / 525k before the readahead commit, 68k / 150k after (ratio ~0.45, was 0.28);
  ns/op L 94-224 us vs A 14-92 us: the gap is the miss latency (one NVMe read per 4 KiB), not a surviving cache.
* seqread_cold sectors identical before/after; hot rows (open_close, seqread_cached, randread_cached, exec) within
  the run-to-run spread of A.
Open: f2fs getdents/stat_cold read far more sectors than Linux; f2fs cold random miss costs ~90 us on L.

## f2fs metadata readahead (lane f2fsmra, 2026-12-12)
In-guest trace (x86_64 KVM, block reads per cold op, `f2fs.mra`=8 fixed): getdents_10k 18 commands / 144 blocks (1152
sectors, same as Linux, so the 80952 figure above is not reproducible on main 18d515b3); stat_cold 258 commands x 8 blocks
(16512 sectors, same as Linux). Sector counts match Linux; the gap was the number of sequential miss rounds (about 400 us
each). The window is now adaptive (`BlockCache::ra_window_meta`): base `f2fs.mra` (8); a first miss landing where the
previous window ended quadruples it up to `FETCH_MAX` (32), any other miss resets to the base. Fixed mra sweep, stat_cold
ns/op: mra=1 66 us, 8 52 us, 32 11 us; adaptive: 9.3 us (Linux 14-20 us); getdents 190-390 ns/entry (was 733); sectors
16512 / 1344. Hot rows unchanged. randread_4k_cold is a data-path miss (pc_fill, one 4 KiB command per miss) and does not
depend on mra: still open.

## f2fs read(2) readahead = Linux request-sized (lane rara, 2026-12-12)
The fscore filemap already has a Linux-style per-file read state (`pagecache::ra_window_read`: a miss that is neither at page 0 nor
at the previous fill's end reads exactly the request and resets the window; a miss at the end of the last fill doubles it, first read
4x/2x the request, min 4 pages). f2fs opted out (`ra_fault_sizing`, 16-page window per miss, 11822ca8f), which caused the 4.2x over-read.
Fix: f2fs drops the override, so plain reads use `ra_window_read` like xfs/ext; mmap/exec faults keep the separate fault state (`ra_window`).
perfab x86_64 KVM, median of 3, fs_f2fs (A = Linux first, L second): randread_4k_cold sectors 144112 / 525472 -> 119792 / 143680 (1.2x);
ns/op 100 us / 2.3 us (hits on the over-read) -> 122 us / 96.6 us (parity); seqread_cold 2.11 / 3.05 -> 1.87 / 2.70 GB/s (sectors identical,
spread of the loaded host); mmap_fault_cold sectors 131088 / 131456 unchanged; randread_4k_cached 0.93 / 0.97 -> 1.07 / 1.23 us (noise);
stat_hot_t1 0.90 / 0.48 -> 1.0 / 0.52 us. fs_xfs unchanged (already request-sized).
