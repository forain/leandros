# File-system baseline numbers

This page holds the latest measured number for every file-system row of `ec2bench`, the Linux numbers to compare with, and the known slow spots. The last full run against Linux is from 2026-12-10. Many rows were measured again later, each in a partial run, so the tables below are grouped by the day of the measurement and every row appears once, in the newest table that has it.

All numbers are from x86_64 KVM guests on one development machine (16 cores in two L3 domains), with the two vCPUs of a guest on one L3 domain unless a table says otherwise. Rows are described in [perfab](../perfab.md); the rules for a clean run are in [Performance notes](README.md#rules-for-a-number-that-counts). A **score** is Linux time divided by LeandrOS time for time rows and LeandrOS divided by Linux for throughput rows, so a score below 1.00 means LeandrOS is behind.

To take a new baseline, run this on a quiet machine (about half an hour) and replace the tables:

```bash
./scripts/build-all.sh --arch x86_64
scripts/perfab/perfab.sh --groups fs --reps 5 all
```

## Linux reference

Measured 2026-12-10, Alpine edge kernel 7.3.7-virt, 2 vCPUs, medians of 5 repetitions, host idle (load average about 1). Linux itself moves by up to 30% between boots (f2fs `stat_hot_t1` read 771 and 1023 ns in two runs of that day).

| Row | Unit | tmpfs | f2fs | xfs |
|---|---|---:|---:|---:|
| `stat_hot_t1` | ns | 860 | 1023 | 959 |
| `stat_hot_t4` | ns | 1670 | 1991 | 1817 |
| `stat_missing_t1` | ns | 1233 | 764 | 740 |
| `open_close_t1` | ns | 1468 | 1720 | 1440 |
| `open_close_t4` | ns | 3004 | 3358 | 3029 |
| `stat_cold` | ns | 1436 | 67280 | 10943 |
| `getdents_10k` hot | ns per entry | 182 | 121 | 119 |
| `getdents_10k` cold | ns per entry | 287 | 7902 | 304 |
| `seqread_cached` | MB/s | 12967 | 15719 | 17314 |
| `seqread_cold` | MB/s | 12518 | 1795 | 2870 |
| `randread_4k_cached` | ns | 975 | 973 | 824 |
| `randread_4k_cold` | ns | 985 | 109378 | 103108 |
| `mmap_fault_cached` | ns per page | 993 | 187 | 91 |
| `mmap_fault_cold` | ns per page | 944 | 2572 | 1469 |
| `exec_small` | µs | 101 | 96 | 92 |
| `create_unlink_t1` | ns | 5413 | 14643 | |
| `create_unlink_t4` | ns | 10970 | 30237 | |
| `write_fsync_4k` | µs | 1.0 | 1730 | |
| `untar_sim` | µs per file | 9 | 14 | |
| `copy_rw` | MB/s | 3410 | 1034 | |
| `copy_file_range` | MB/s | 2839 | 1127 | |

## LeandrOS, latest number for each row

### Hot stat and open (2026-12-12)

Measured in the guest with `ec2bench fs ROW DIR 2`, 4 vCPUs, median of 3, on a busy host (load average 8 to 10). Values are ns for each operation.

| Row | tmpfs | f2fs |
|---|---:|---:|
| `stat_hot_t1` | 541 | 533 |
| `stat_hot_t4` | 769 | 682 |
| `stat_missing_t1` | 766 | 771 |
| `open_close_t1` | 1232 | 1579 |
| `open_close_t4` | 3038 | 4100 to 5600 |

A perfab run of the same day against Linux (2 vCPUs, tmpfs, 3 repetitions) gave these scores: `stat_hot_t1` 515 ns against 780 to 830 (1.6), `open_close_t1` 1262 against 1276 (0.99), `open_close_t4` 3720 against 2870 (0.76). The f2fs rows were not run against Linux that day.

For xfs the only later numbers are from 2026-12-13 with `sched.prof=1` (which costs a few percent): `stat_hot_t1` 1263 ns and `open_close_t1` 1800 ns.

### Create, unlink, copy and fsync (2026-12-13)

perfab with 2 vCPUs, medians of 3 to 5 repetitions, host load average 3 to 5. The Linux column is from a run of the same day.

| Row | Unit | LeandrOS | Linux | Score |
|---|---|---:|---:|---:|
| f2fs `create_unlink_t1` | ns | 10932 | 12149 | 1.11 |
| f2fs `create_unlink_t4` | ns | 40341 | 23689 | 0.59 |
| tmpfs `create_unlink_t1` | ns | 7564 | 4740 | 0.63 |
| tmpfs `create_unlink_t4` | ns | 17402 | 9674 | 0.56 |
| f2fs `copy_file_range` | MB/s | 770 | 1277 | 0.60 |
| f2fs `copy_rw` | MB/s | 825 | 1194 | 0.69 |
| f2fs `write_fsync_4k` | µs | 2287 | 1353 | 0.59 |

The `write_fsync_4k` number is from before the second flush of an `fsync` was removed on the same day (see the slow spots below).

### Mapped-file faults and exec (2026-12-13)

perfab with 2 vCPUs, LeandrOS only, default options. More in [Mapped-file faults](mmapfault.md).

| Row | Unit | tmpfs | f2fs | xfs |
|---|---|---:|---:|---:|
| `mmap_fault_cached` (9 samples, `sched.prof=1`) | ns per page | 204 | 185 | 182 |
| `mmap_fault_cold` | ns per page | | 1368 | |
| `exec_small` | µs | 67 to 68 | 69 to 77 | |

### f2fs reads and directories (2026-12-11)

perfab with 2 vCPUs, LeandrOS only, medians of 5 repetitions, host load average 1 to 3.

| Row | Unit | f2fs |
|---|---|---:|
| `randread_4k_cached` | ns | 865 |
| `seqread_cached` | MB/s | 14899 |
| `seqread_cold` | MB/s | 3298 |
| `getdents_10k` hot | ns per entry | 53 |
| `getdents_10k` cold | ns per entry | 228 |
| `stat_cold` | ns | 13494 |
| `untar_sim` | µs per file | 17 |

`randread_4k_cold` on f2fs changed the day after: a read that misses the cache reads a window of the size of the request, as on xfs and tmpfs. One miss takes about 97 µs (Linux about 122 µs) and reads 1.2 times the sectors Linux reads (2026-12-12).

### Rows not measured since the full run (2026-12-10)

perfab with 2 vCPUs, medians of 5 repetitions, host idle. The score is in brackets. These numbers are older than the typed stat and open paths and the per-frame reference counts, so the xfs metadata rows and the fault rows are certainly better today.

| Row | Unit | tmpfs | xfs |
|---|---|---:|---:|
| `stat_hot_t4` | ns | | 11406 (0.16) |
| `stat_missing_t1` | ns | | 2687 (0.28) |
| `open_close_t4` | ns | | 13840 (0.22) |
| `stat_cold` | ns | 4706 (0.31) | 83870 (0.13) |
| `getdents_10k` hot | ns per entry | 324 (0.56) | 234 (0.51) |
| `getdents_10k` cold | ns per entry | 438 (0.66) | 786 (0.39) |
| `seqread_cached` | MB/s | 5950 (0.46) | 5492 (0.32) |
| `seqread_cold` | MB/s | 5996 (0.48) | 2122 (0.74) |
| `randread_4k_cached` | ns | 5271 (0.18) | 13089 (0.06) |
| `randread_4k_cold` | ns | 5215 (0.19) | 85159 (1.21) |
| `mmap_fault_cold` | ns per page | 429 (2.20) | 1679 (0.87) |
| `exec_small` | µs | | 192 (0.48) |
| `untar_sim` | µs per file | 17 (0.53) | |
| `copy_rw` | MB/s | 1847 (0.54) | |
| `copy_file_range` | MB/s | 2069 (0.73) | |
| `write_fsync_4k` | µs | 2.5 (0.40) | |

`dropcheck` (the cache is dropped and a 64 MiB read must go back to the device) passed on f2fs and xfs in every run.

## Known slow spots

| Rows | Cause | State |
|---|---|---|
| f2fs `create_unlink_t4`, `open_close_t4` | Every f2fs operation takes the one lock of all f2fs mounts (`F2FS_MOUNTS`). A create and an unlink together take it about three times, and four threads on two vCPUs wait for each other. | A convoy on this lock was removed on 2026-12-13 (76 to 40 µs for a pair with four threads; see `IoMutex` in [Scheduler](../../kernel/scheduler.md)). Still open: the directory's cached attributes are dropped after every create and unlink instead of being refreshed. A lock for each mount would not help a benchmark with one busy volume. |
| tmpfs `create_unlink_*`, `open_close_t4` | memfs has one lock (`st`) for each mount, and `getattr`, create, unlink, open and release all take it. In the profile of 2026-12-13 the lookup cache of fscore and the spin-lock accounting hook (`kapi_spin_held`) took 14% and 10%. | Open. |
| f2fs `write_fsync_4k` | An `fsync` wrote the data, flushed, wrote its record and flushed again; Linux flushes once. A flush costs 0.7 to 1 ms on the test machine, a write 40 to 70 µs. | Since 2026-12-13 the record carries a checksum of the data and the first flush is gone (`f2fs.rfdcrc=0` brings it back). Not measured since. |
| f2fs `copy_rw`, `copy_file_range` | Both are a 64 MiB write loop and an `fsync`; f2fs has no block sharing, so `copy_file_range` is a read and a write in the kernel. The time is the checkpoints that the writer triggers. | A checkpoint writes data in runs of up to 256 blocks on NVMe and virtio-blk (`NVME_RUN` in `servers/f2fs/src/durable.rs`). Runs of 1024 blocks copy no faster on the whole (800 and 782 MB/s) and hold the mount lock so long that readers stall for more than two seconds on a loaded machine (suite `f2fsatomic`). |
| Cached reads (`seqread_cached`, `randread_4k_cached`) on tmpfs and xfs | A cached `read` cost 307 ns (f2fs), 310 ns (xfs) and 425 ns (tmpfs) for each 4 KiB page on 2026-12-13, and about 70% of that was the copy, done under the lock of the page cache. Why one cached 4 KiB read on xfs took 13 µs on 2026-12-10 was never looked into. | Open; measure first. |
| xfs `stat_cold` | Not looked into. | Open. |
| Servers built as modules (f2fs) | Each spin lock taken in a module calls the accounting hook `kapi_spin_held` through a pointer: 15% of f2fs `open_close` on 2026-12-11. | Open; fewer locks for each operation is the fix. |
| Every 4-thread row | The vCPUs of the guest sit on two L3 caches. | Pin the guest; see [Cross-L3 effects](xl3.md). |
