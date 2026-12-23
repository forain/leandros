# File-system perf baseline, 2026-12-10 (lane fsquiet2)

> **Historical numbers** (2026-12-10). Taken before f2fs moved to fscore for good and before the fast stat, open and write paths.

Quiet-host re-take of `fs-baseline-2026-12-08.md` on main 766ad527 (fsquick + pathframe, memfs tmpfs, f2fs on fscore behind `fscore.fs=f2fs` default OFF, sysfs on synth).

## Method

x86_64 KVM on the 7950X desktop, perfab `--groups fs`, 2 vCPUs per guest, same Linux-mkfs'd f2fs/xfs images on both guests, Linux = Alpine edge 7.3.7-virt, release build of main rebuilt in slot2 (the 14:48 images failed every execve with ENOEXEC, rebuilt via build-all.sh, then fine). Cells are medians of 5 reps; **ratio = Linux/LeandrOS for time rows, LeandrOS/Linux for throughput rows (below 1.00 LeandrOS is behind)**; "12-08 ratio" is the old baseline (noisy, host load 9-34); "change" = ratio now / ratio 12-08 (above 1.00 is better). Rows with 12-08 ratio `-` are new metrics (gb_per_s duplicates, `us_per_file_rm`).

Quiet: the host was freshly rebooted with nothing else running. 1-min host load at the start of each run (from `uptime`):

| run | what | load before |
|---|---|---|
| run1 | default cmdline, 5 reps, L on cpus 6,8 (see bimodal note, superseded for t4 rows) | 0.88 |
| run1b | default cmdline, 5 reps, `PERFAB_CPUS="1 2 3 5 6 7"` (L on 5,6) | 0.72 |
| run2 | `fscore.fs=f2fs`, 5 reps, L on 5,7 | 1.36 |
| A/B 6 batches | main/old x 3 reps x 3, `--cases "fs_f2fs fs_xfs"` | 1.16 1.43 1.52 1.55 1.40 1.41 (main-1, old-1, main-2, old-2, main-3, old-3) |

The tables below use run1b (default cmdline) and run2 (knob ON). Raw reports: /data/perfab-fsquiet/report-run1.md, report-run1b.md, report-run2.md.

## Headlines

* tmpfs (memfs default): worse than 12-08 on most rows. Cached sequential read 5.9 GB/s vs 11 GB/s before (ratio 1.03 -> 0.46), cached random 4k read 5.3 us vs 1.6 us (0.66 -> 0.18), mmap fault 436 ns vs 120 ns (8.1 -> 2.3), create/unlink 4 threads 48 us vs 24 us. Best row: mmap_fault_cached 2.28 (Linux 993 ns); worst: stat_hot_t4 0.12 and randread_4k_cached 0.18.
* f2fs (default, fscore OFF): mostly better than 12-08 on the metadata rows (open_close_t4 0.08 -> 0.22, stat_hot_t4 0.08 -> 0.17, stat_missing 0.13 -> 0.24, getdents hot 2.2 -> 4.8); worst now stat_missing_t1 0.24, randread_4k_cached 0.24, stat_hot_t1 0.30; best getdents cold 33 and stat_cold 4.5. cached seqread is 0.55 against Linux 15.7 GB/s (Linux faster than on 12-08).
* f2fs with `fscore.fs=f2fs`: metadata rows equal or slightly better, but getdents hot 787 ns vs 25 ns with the knob OFF (0.11), create_unlink_t4 155 us (0.14 vs 0.28 OFF), randread_cold 53 us (vs 13 us OFF), write_fsync 0.39.
* xfs: exec works now (12-08 ran ENOEXEC) and hot stat/open dropped from 65-140 us to 3-11 us (ratio 0.01 -> 0.16-0.29), still read-only. Worst now: randread_4k_cached 0.06 (13 us vs 0.8 us), stat_cold 0.13; best randread_cold 1.21.

### tmpfs (default cmdline, 5 reps)

| row | metric | Linux | LeandrOS | ratio | 12-08 ratio | change |
|---|---|---|---|---|---|---|
| fs_tmpfs/copy_file_range | mb_per_s | 2839 | 2069 | 0.73 | 0.88 | 0.83x |
| fs_tmpfs/copy_rw | mb_per_s | 3410 | 1847 | 0.54 | 0.96 | 0.56x |
| fs_tmpfs/create_unlink_t1 | ns_per_op | 5413 | 12512 | 0.43 | 0.66 | 0.65x |
| fs_tmpfs/create_unlink_t4 | ns_per_op | 10970 | 47992 | 0.23 | 0.43 | 0.53x |
| fs_tmpfs/exec_small | us_per_op | 101.0 | 172.0 | 0.59 | 0.47 | 1.26x |
| fs_tmpfs/getdents_10k | cold_ns_per_entry | 287.0 | 438.0 | 0.66 | 6.12 | 0.11x |
| fs_tmpfs/getdents_10k | ns_per_op | 182.0 | 324.0 | 0.56 | 4.42 | 0.13x |
| fs_tmpfs/mmap_fault_cached | ns_per_op | 993.0 | 436.0 | 2.28 | 8.13 | 0.28x |
| fs_tmpfs/mmap_fault_cold | ns_per_op | 944.0 | 429.0 | 2.20 | 8.22 | 0.27x |
| fs_tmpfs/open_close_t1 | ns_per_op | 1468 | 4896 | 0.30 | 0.35 | 0.86x |
| fs_tmpfs/open_close_t4 | ns_per_op | 3004 | 17550 | 0.17 | 0.26 | 0.65x |
| fs_tmpfs/randread_4k_cached | ns_per_op | 975.0 | 5271 | 0.18 | 0.66 | 0.27x |
| fs_tmpfs/randread_4k_cold | ns_per_op | 985.0 | 5215 | 0.19 | 0.55 | 0.35x |
| fs_tmpfs/seqread_cached | gb_per_s | 13.0 | 5.95 | 0.46 | - | - |
| fs_tmpfs/seqread_cached | mb_per_s | 12967 | 5950 | 0.46 | 1.03 | 0.45x |
| fs_tmpfs/seqread_cold | gb_per_s | 12.5 | 6.00 | 0.48 | - | - |
| fs_tmpfs/seqread_cold | mb_per_s | 12518 | 5996 | 0.48 | 0.90 | 0.53x |
| fs_tmpfs/stat_cold | ns_per_op | 1436 | 4706 | 0.31 | 0.34 | 0.91x |
| fs_tmpfs/stat_hot_t1 | ns_per_op | 860.0 | 3647 | 0.24 | 0.25 | 0.96x |
| fs_tmpfs/stat_hot_t4 | ns_per_op | 1670 | 14020 | 0.12 | 0.15 | 0.80x |
| fs_tmpfs/stat_missing_t1 | ns_per_op | 1233 | 3523 | 0.35 | 0.26 | 1.35x |
| fs_tmpfs/untar_sim | us_per_file | 9.00 | 17.0 | 0.53 | 0.70 | 0.76x |
| fs_tmpfs/untar_sim | us_per_file_rm | 6.00 | 8.00 | 0.75 | - | - |
| fs_tmpfs/write_fsync_4k | us_per_op | 1.00 | 2.50 | 0.40 | 0.43 | 0.93x |

### f2fs (default cmdline, 5 reps)

| row | metric | Linux | LeandrOS | ratio | 12-08 ratio | change |
|---|---|---|---|---|---|---|
| fs_f2fs/copy_file_range | mb_per_s | 1127 | 502.3 | 0.45 | 0.34 | 1.32x |
| fs_f2fs/copy_rw | mb_per_s | 1034 | 406.1 | 0.39 | 0.51 | 0.76x |
| fs_f2fs/create_unlink_t1 | ns_per_op | 14643 | 18820 | 0.78 | 0.80 | 0.97x |
| fs_f2fs/create_unlink_t4 | ns_per_op | 30237 | 108445 | 0.28 | 0.25 | 1.12x |
| fs_f2fs/exec_small | us_per_op | 96.0 | 160.0 | 0.60 | 0.63 | 0.95x |
| fs_f2fs/getdents_10k | cold_ns_per_entry | 7902 | 238.0 | 33.20 | 19.96 | 1.66x |
| fs_f2fs/getdents_10k | ns_per_op | 121.0 | 25.0 | 4.84 | 2.23 | 2.17x |
| fs_f2fs/mmap_fault_cached | ns_per_op | 187.0 | 407.0 | 0.46 | 0.73 | 0.63x |
| fs_f2fs/mmap_fault_cold | ns_per_op | 2572 | 1600 | 1.61 | 2.22 | 0.73x |
| fs_f2fs/open_close_t1 | ns_per_op | 1720 | 3938 | 0.44 | 0.28 | 1.57x |
| fs_f2fs/open_close_t4 | ns_per_op | 3358 | 15126 | 0.22 | 0.08 | 2.75x |
| fs_f2fs/randread_4k_cached | ns_per_op | 973.0 | 4026 | 0.24 | 0.26 | 0.92x |
| fs_f2fs/randread_4k_cold | ns_per_op | 109378 | 12890 | 8.49 | 10.67 | 0.80x |
| fs_f2fs/seqread_cached | gb_per_s | 15.7 | 8.67 | 0.55 | - | - |
| fs_f2fs/seqread_cached | mb_per_s | 15719 | 8671 | 0.55 | 1.00 | 0.55x |
| fs_f2fs/seqread_cold | gb_per_s | 1.79 | 2.30 | 1.28 | - | - |
| fs_f2fs/seqread_cold | mb_per_s | 1795 | 2298 | 1.28 | 1.32 | 0.97x |
| fs_f2fs/stat_cold | ns_per_op | 67280 | 15059 | 4.47 | 3.59 | 1.25x |
| fs_f2fs/stat_hot_t1 | ns_per_op | 1023 | 3390 | 0.30 | 0.28 | 1.07x |
| fs_f2fs/stat_hot_t4 | ns_per_op | 1991 | 11444 | 0.17 | 0.08 | 2.12x |
| fs_f2fs/stat_missing_t1 | ns_per_op | 764.0 | 3154 | 0.24 | 0.13 | 1.85x |
| fs_f2fs/untar_sim | us_per_file | 14.0 | 15.0 | 0.93 | 0.88 | 1.06x |
| fs_f2fs/untar_sim | us_per_file_rm | 11.0 | 12.0 | 0.92 | - | - |
| fs_f2fs/write_fsync_4k | us_per_op | 1730 | 2701 | 0.64 | 0.50 | 1.28x |

### xfs (default cmdline, 5 reps)

| row | metric | Linux | LeandrOS | ratio | 12-08 ratio | change |
|---|---|---|---|---|---|---|
| fs_xfs/exec_small | us_per_op | 92.0 | 192.0 | 0.48 | 0.01 | 48.00x |
| fs_xfs/getdents_10k | cold_ns_per_entry | 304.0 | 786.0 | 0.39 | 0.52 | 0.75x |
| fs_xfs/getdents_10k | ns_per_op | 119.0 | 234.0 | 0.51 | 0.61 | 0.84x |
| fs_xfs/mmap_fault_cached | ns_per_op | 91.0 | 398.0 | 0.23 | 1.09 | 0.21x |
| fs_xfs/mmap_fault_cold | ns_per_op | 1469 | 1679 | 0.87 | 12.21 | 0.07x |
| fs_xfs/open_close_t1 | ns_per_op | 1440 | 4279 | 0.34 | 0.02 | 17.00x |
| fs_xfs/open_close_t4 | ns_per_op | 3029 | 13840 | 0.22 | 0.02 | 11.00x |
| fs_xfs/randread_4k_cached | ns_per_op | 824.0 | 13089 | 0.06 | 0.08 | 0.75x |
| fs_xfs/randread_4k_cold | ns_per_op | 103108 | 85159 | 1.21 | 3.86 | 0.31x |
| fs_xfs/seqread_cached | gb_per_s | 17.3 | 5.49 | 0.32 | - | - |
| fs_xfs/seqread_cached | mb_per_s | 17314 | 5492 | 0.32 | 0.49 | 0.65x |
| fs_xfs/seqread_cold | gb_per_s | 2.87 | 2.12 | 0.74 | - | - |
| fs_xfs/seqread_cold | mb_per_s | 2870 | 2122 | 0.74 | 0.83 | 0.89x |
| fs_xfs/stat_cold | ns_per_op | 10943 | 83870 | 0.13 | 0.17 | 0.76x |
| fs_xfs/stat_hot_t1 | ns_per_op | 959.0 | 3265 | 0.29 | 0.01 | 29.00x |
| fs_xfs/stat_hot_t4 | ns_per_op | 1817 | 11406 | 0.16 | 0.01 | 16.00x |
| fs_xfs/stat_missing_t1 | ns_per_op | 740.0 | 2687 | 0.28 | 0.01 | 28.00x |

### f2fs with fscore.fs=f2fs (5 reps)

| row | metric | Linux | LeandrOS | ratio | 12-08 ratio | change |
|---|---|---|---|---|---|---|
| fs_f2fs/copy_file_range | mb_per_s | 1276 | 577.6 | 0.45 | 0.34 | 1.32x |
| fs_f2fs/copy_rw | mb_per_s | 1145 | 610.1 | 0.53 | 0.51 | 1.04x |
| fs_f2fs/create_unlink_t1 | ns_per_op | 10973 | 18463 | 0.59 | 0.80 | 0.74x |
| fs_f2fs/create_unlink_t4 | ns_per_op | 22130 | 154560 | 0.14 | 0.25 | 0.56x |
| fs_f2fs/exec_small | us_per_op | 69.0 | 130.0 | 0.53 | 0.63 | 0.84x |
| fs_f2fs/getdents_10k | cold_ns_per_entry | 5683 | 1027 | 5.53 | 19.96 | 0.28x |
| fs_f2fs/getdents_10k | ns_per_op | 85.0 | 787.0 | 0.11 | 2.23 | 0.05x |
| fs_f2fs/mmap_fault_cached | ns_per_op | 180.0 | 309.0 | 0.58 | 0.73 | 0.79x |
| fs_f2fs/mmap_fault_cold | ns_per_op | 1947 | 1436 | 1.36 | 2.22 | 0.61x |
| fs_f2fs/open_close_t1 | ns_per_op | 1329 | 4211 | 0.32 | 0.28 | 1.14x |
| fs_f2fs/open_close_t4 | ns_per_op | 2698 | 13460 | 0.20 | 0.08 | 2.50x |
| fs_f2fs/randread_4k_cached | ns_per_op | 760.0 | 3969 | 0.19 | 0.26 | 0.73x |
| fs_f2fs/randread_4k_cold | ns_per_op | 92702 | 53060 | 1.75 | 10.67 | 0.16x |
| fs_f2fs/seqread_cached | gb_per_s | 18.1 | 9.34 | 0.52 | - | - |
| fs_f2fs/seqread_cached | mb_per_s | 18105 | 9338 | 0.52 | 1.00 | 0.52x |
| fs_f2fs/seqread_cold | gb_per_s | 2.46 | 2.96 | 1.20 | - | - |
| fs_f2fs/seqread_cold | mb_per_s | 2460 | 2963 | 1.20 | 1.32 | 0.91x |
| fs_f2fs/stat_cold | ns_per_op | 58669 | 13927 | 4.21 | 3.59 | 1.17x |
| fs_f2fs/stat_hot_t1 | ns_per_op | 771.0 | 2513 | 0.31 | 0.28 | 1.11x |
| fs_f2fs/stat_hot_t4 | ns_per_op | 1556 | 10218 | 0.15 | 0.08 | 1.88x |
| fs_f2fs/stat_missing_t1 | ns_per_op | 605.0 | 2347 | 0.26 | 0.13 | 2.00x |
| fs_f2fs/untar_sim | us_per_file | 13.0 | 20.0 | 0.65 | 0.88 | 0.74x |
| fs_f2fs/untar_sim | us_per_file_rm | 9.00 | 12.0 | 0.75 | - | - |
| fs_f2fs/write_fsync_4k | us_per_op | 908.5 | 2340 | 0.39 | 0.50 | 0.78x |


## Suspect rows: A/B main 766ad527 vs 057c6d3c (before fsquick/pathframe)

Built both in slot2, 9 reps each as 3 interleaved batches (main, old, main, old, ...), each batch a fresh boot of both guests; ns_per_op, median (min-max) over 9 reps. Linux is the same in both columns (stable, 1.56-1.58 us for stat_hot_t4).

| row | Linux main-runs | Linux old-runs | main 766ad527 median (min-max) | old 057c6d3c median (min-max) | main/old |
|---|---|---|---|---|---|
| fs_f2fs/create_unlink_t4 | 22144 (22080-22201) n=9 | 22127 (22044-22246) n=9 | 86314 (84487-185489) n=9 | 113242 (111935-114315) n=9 | 0.76 |
| fs_xfs/stat_hot_t4 | 1585 (1579-1591) n=9 | 1581 (1574-1594) n=9 | 10221 (10090-35503) n=9 | 10006 (9791-10118) n=9 | 1.02 |
| fs_f2fs/stat_hot_t4 | 1566 (1558-1572) n=9 | 1567 (1555-1576) n=9 | 9088 (8841-34280) n=9 | 20377 (20142-20528) n=9 | 0.45 |
| fs_f2fs/stat_hot_t1 | 772 (769-776) n=9 | 773 (770-775) n=9 | 2687 (2633-2775) n=9 | 2907 (2883-2950) n=9 | 0.92 |
| fs_xfs/stat_hot_t1 | 783 (781-789) n=9 | 782 (778-787) n=9 | 2484 (2445-2614) n=9 | 2603 (2594-2635) n=9 | 0.95 |
| fs_f2fs/open_close_t4 | 2700 (2692-2721) n=9 | 2712 (2697-2718) n=9 | 12587 (11573-41057) n=9 | 35440 (35157-35786) n=9 | 0.36 |
| fs_f2fs/create_unlink_t1 | 10979 (10947-11014) n=9 | 10987 (10965-11032) n=9 | 15426 (15202-15942) n=9 | 16531 (16409-16661) n=9 | 0.93 |

Per-batch values of the three suspect rows on LeandrOS (3 reps each, ns):

| batch | L vCPUs | f2fs stat_hot_t4 | f2fs create_unlink_t4 | xfs stat_hot_t4 |
|---|---|---|---|---|
| main-1 | 5,8 | 33911 34280 34024 | 182606 184820 185489 | 35180 35503 35238 |
| main-2 | 5,6 | 8920 9088 8841 | 85410 87729 86314 | 10110 10140 10333 |
| main-3 | 6,7 | 8921 9162 8857 | 84918 84487 86102 | 10107 10221 10090 |
| old-1 | 5,6 | 20177 20377 20431 | 112886 113293 114315 | 9975 10029 10006 |
| old-2 | 4,5 | 20249 20528 20437 | 112790 113584 113411 | 10053 10052 10118 |
| old-3 | 6,7 | 20142 20243 20380 | 111935 112843 113242 | 9791 9934 9896 |

### Verdicts

* **f2fs create_unlink_t4**: main is better in the fast mode, 85 us vs 113 us (old), i.e. pathframe/fsquick helped. In the slow mode it is 185 us (worse than old). That slow mode is the bimodal bug below, not a steady regression.
* **xfs stat_hot_t4**: no regression. Fast mode 10.1 us = old 10.0 us; slow mode 35 us.
* f2fs stat_hot_t4 and open_close_t4 are also better than old in the fast mode (9 us vs 20 us, 12.6 us vs 35 us) and 1.7-3x worse in the slow mode.
* t1 rows (stat_hot_t1) are stable and 5-8% faster on main than old; not bimodal.

### Bimodal 4-thread rows on main (open, being investigated in lane t4mode)

Within one boot the result is steady (spread under 2%), but between boots the 4-thread rows on main come out either fast (f2fs stat_hot_t4 about 8.9 us, xfs 10.1 us, f2fs create_unlink_t4 85 us) or slow (34 us, 35 us, 185 us); the old build was always the same (20 us / 10 us / 113 us). Only observation, not a root cause: both slow boots (run1 with L on cpus 6,8 and main-1 with L on 5,8) had the two L vCPUs on different L3 instances (7950X: cpus 0-7 and 8-15 are separate L3s), while all fast boots (run1b 5,6; run2 5,7; main-2 5,6; main-3 6,7) had both on the same L3. The old build's two boots (5,6 and 4,5, 6,7) were never cross-L3, so this correlation does not show it is main-only. Both guests are pinned by perfab to idle host cores at random; pin explicitly with `PERFAB_CPUS` when comparing 4-thread rows.

## Open items found on the way

* tmpfs on memfs: read-side rows regressed about 2x (seqread, randread, mmap fault); worth a lane.
* `fscore.fs=f2fs`: getdents hot 32x slower than knob OFF, create_unlink_t4 1.4x slower, cold random read 4x slower (the xfs collapse under this knob is being handled in lane t4mode).
* No sched.prof/lockstat capture (skipped).
