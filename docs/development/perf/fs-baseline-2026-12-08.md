# File-system perf baseline, 2026-12-08 (lane fsperf)

> **Historical numbers** (2026-12-08, noisy host). Replaced by the [quiet baseline](fs-baseline-2026-12-10.md).

x86_64 KVM, perfab `--groups fs --reps 3`, 2 vCPUs per guest, same f2fs / xfs images on both guests, Linux = Alpine edge 7.3.7-virt.
**NOISY**: the host 1-min load was 9 to 34 during the run (limit for a clean baseline: 6) with other lanes' builds and farm runs active, so read the ratios as rough; re-take on a quiet host before gating on them. LeandrOS xfs is read-only; its `exec_small` row ran with errno 8 (ENOEXEC, xfs exec is not wired until lane 4; the time shown is the failing fork+exec, not a result).

Score = LeandrOS / Linux for throughput and Linux / LeandrOS for time rows: below 1.00 LeandrOS is behind. Cells are median (IQR) of 3 reps.

| row | metric | Linux | LeandrOS | score |
|---|---|---|---|---|
| fs_xfs/stat_missing_t1 | ns_per_op | 686.0 (684.5-829.5) | 113801 (111616-116240) | 0.01 |
| fs_xfs/stat_hot_t1 | ns_per_op | 929.0 (896.0-1115) | 67039 (66856-68914) | 0.01 |
| fs_xfs/exec_small | us_per_op | 92.0 (90.0-189.5) | 6447 (6298-7179) | 0.01 |
| fs_xfs/stat_hot_t4 | ns_per_op | 1991 (1863-2268) | 134431 (134250-146437) | 0.01 |
| fs_xfs/open_close_t4 | ns_per_op | 3137 (3063-3663) | 142664 (139117-144456) | 0.02 |
| fs_xfs/open_close_t1 | ns_per_op | 1517 (1486-1822) | 67884 (65950-68677) | 0.02 |
| fs_xfs/randread_4k_cached | ns_per_op | 1003 (970.0-1299) | 12654 (12098-13174) | 0.08 |
| fs_f2fs/open_close_t4 | ns_per_op | 3231 (3220-3822) | 40274 (40122-48371) | 0.08 |
| fs_f2fs/stat_hot_t4 | ns_per_op | 1988 (1957-2279) | 23984 (23365-25138) | 0.08 |
| fs_f2fs/stat_missing_t1 | ns_per_op | 853.0 (783.5-886.0) | 6729 (6425-6859) | 0.13 |
| fs_tmpfs/stat_hot_t4 | ns_per_op | 1670 (1658-2031) | 11032 (10484-12003) | 0.15 |
| fs_xfs/stat_cold | ns_per_op | 15370 (12353-18378) | 88904 (87890-90820) | 0.17 |
| fs_tmpfs/stat_hot_t1 | ns_per_op | 800.0 (790.0-975.5) | 3189 (3042-3586) | 0.25 |
| fs_f2fs/create_unlink_t4 | ns_per_op | 27462 (27008-36782) | 107871 (107258-131436) | 0.25 |
| fs_tmpfs/stat_missing_t1 | ns_per_op | 1249 (1168-1486) | 4801 (4715-5726) | 0.26 |
| fs_f2fs/randread_4k_cached | ns_per_op | 1039 (996.5-1331) | 3966 (3908-5452) | 0.26 |
| fs_tmpfs/open_close_t4 | ns_per_op | 3051 (2886-3533) | 11577 (11454-13150) | 0.26 |
| fs_f2fs/open_close_t1 | ns_per_op | 1580 (1539-1866) | 5624 (5214-6358) | 0.28 |
| fs_f2fs/stat_hot_t1 | ns_per_op | 946.0 (910.5-1086) | 3356 (3334-3390) | 0.28 |
| fs_f2fs/copy_file_range | mb_per_s | 971.8 (784.5-1060) | 330.7 (219.3-339.6) | 0.34 |
| fs_tmpfs/stat_cold | ns_per_op | 1130 (1114-1606) | 3285 (3079-4561) | 0.34 |
| fs_tmpfs/open_close_t1 | ns_per_op | 1342 (1310-1651) | 3850 (3670-4356) | 0.35 |
| fs_tmpfs/write_fsync_4k | us_per_op | 0.90 (0.85-0.95) | 2.10 (2.10-2.30) | 0.43 |
| fs_tmpfs/create_unlink_t4 | ns_per_op | 10330 (10204-11050) | 23923 (23341-25607) | 0.43 |
| fs_tmpfs/exec_small | us_per_op | 93.0 (90.5-97.5) | 198.0 (194.5-327.5) | 0.47 |
| fs_xfs/seqread_cached | mb_per_s | 11560 (9864-13321) | 5648 (5170-5830) | 0.49 |
| fs_f2fs/write_fsync_4k | us_per_op | 1518 (1422-2080) | 3047 (2717-3629) | 0.50 |
| fs_f2fs/copy_rw | mb_per_s | 922.0 (770.7-941.5) | 468.6 (364.1-520.7) | 0.51 |
| fs_xfs/getdents_10k (cold) | cold_ns_per_entry | 350.0 (346.0-569.5) | 667.0 (663.0-694.0) | 0.52 |
| fs_tmpfs/randread_4k_cold | ns_per_op | 993.0 (946.5-1112) | 1805 (1702-2186) | 0.55 |
| fs_xfs/getdents_10k (hot) | ns_per_op | 116.0 (110.5-158.0) | 191.0 (186.0-205.5) | 0.61 |
| fs_f2fs/exec_small | us_per_op | 97.0 (93.5-223.5) | 153.0 (150.5-216.5) | 0.63 |
| fs_tmpfs/create_unlink_t1 | ns_per_op | 5088 (5020-5192) | 7728 (7280-8678) | 0.66 |
| fs_tmpfs/randread_4k_cached | ns_per_op | 1071 (997.5-1342) | 1613 (1590-2028) | 0.66 |
| fs_tmpfs/untar_sim | us_per_file | 7.00 (7.00-7.50) | 10.0 (8.50-10.0) | 0.70 |
| fs_f2fs/mmap_fault_cached | ns_per_op | 242.0 (221.0-325.0) | 331.0 (313.5-432.5) | 0.73 |
| fs_f2fs/create_unlink_t1 | ns_per_op | 13222 (12774-18350) | 16510 (16226-20406) | 0.80 |
| fs_xfs/seqread_cold | mb_per_s | 2788 (1902-2850) | 2315 (2181-2439) | 0.83 |
| fs_f2fs/untar_sim | us_per_file | 14.0 (14.0-19.5) | 16.0 (15.5-16.5) | 0.88 |
| fs_tmpfs/copy_file_range | mb_per_s | 2298 (2138-2485) | 2021 (1868-2378) | 0.88 |
| fs_tmpfs/seqread_cold | mb_per_s | 11964 (10152-12297) | 10821 (7513-11383) | 0.90 |
| fs_tmpfs/copy_rw | mb_per_s | 3013 (2902-3045) | 2893 (2621-3946) | 0.96 |
| fs_f2fs/seqread_cached | mb_per_s | 8537 (7663-10952) | 8578 (6676-8732) | 1.00 |
| fs_tmpfs/seqread_cached | mb_per_s | 10605 (9325-11671) | 10965 (7721-11444) | 1.03 |
| fs_xfs/mmap_fault_cached | ns_per_op | 130.0 (117.5-157.5) | 119.0 (108.5-133.5) | 1.09 |
| fs_f2fs/seqread_cold | mb_per_s | 2069 (1373-2124) | 2736 (1921-2810) | 1.32 |
| fs_f2fs/mmap_fault_cold | ns_per_op | 3316 (3034-4832) | 1496 (1477-2750) | 2.22 |
| fs_f2fs/getdents_10k (hot) | ns_per_op | 96.0 (95.5-122.0) | 43.0 (37.0-44.0) | 2.23 |
| fs_f2fs/stat_cold | ns_per_op | 83923 (78828-134576) | 23360 (22334-33843) | 3.59 |
| fs_xfs/randread_4k_cold | ns_per_op | 101596 (100444-151847) | 26323 (26091-31562) | 3.86 |
| fs_tmpfs/getdents_10k (hot) | ns_per_op | 168.0 (130.5-299.5) | 38.0 (37.0-70.5) | 4.42 |
| fs_tmpfs/getdents_10k (cold) | cold_ns_per_entry | 300.0 (282.0-382.5) | 49.0 (44.5-64.5) | 6.12 |
| fs_tmpfs/mmap_fault_cached | ns_per_op | 1000 (991.0-1006) | 123.0 (116.5-184.5) | 8.13 |
| fs_tmpfs/mmap_fault_cold | ns_per_op | 987.0 (972.5-1150) | 120.0 (114.5-237.5) | 8.22 |
| fs_f2fs/randread_4k_cold | ns_per_op | 98436 (98089-152242) | 9229 (9106-40661) | 10.67 |
| fs_xfs/mmap_fault_cold | ns_per_op | 1624 (1541-2817) | 133.0 (117.5-144.0) | 12.21 |
| fs_f2fs/getdents_10k (cold) | cold_ns_per_entry | 6648 (6640-10042) | 333.0 (287.0-372.5) | 19.96 |

`dropcheck` (cache dropped, then a 64 MiB re-read must go back to the device): 12 of 12 passes (f2fs and xfs, both OSes, 3 reps).

Reading it (facts from the rows, not yet root-caused): xfs hot stat/open on LeandrOS are 60-110 us (Linux 0.7-1.5 us), consistent with no dentry/inode cache on the xfs path (every lookup re-walks through the 8 MiB metadata cache); f2fs stat/open are 3.5-8x slower (more at 4 threads, 0.08); create/unlink at 4 threads 4x; write+fsync 2x (f2fs) ; cached random 4 KiB reads 4-12x slower per call; cached sequential reads equal on f2fs, 2x slower on xfs. Rows where LeandrOS looks AHEAD of Linux (cold random read 98 us vs 9 us, cold getdents, cold stat, tmpfs mmap fault 1000 vs 123 ns) need a quiet re-run and a look at why before they are believed (LeandrOS may read a larger window on a cold miss; the Linux tmpfs fault row is probably THP/zeroing dominated).
