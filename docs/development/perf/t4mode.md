# t4mode: bimodal 4-thread rows and the fscore.fs=f2fs xfs collapse (2026-12-10)

## Bug 1: bimodal t4 rows per boot = host placement, not the kernel

Symptom (quiet Linux comparison on main 766ad527): per perfab boot, f2fs stat_hot_t4 was either ~8.9 us or ~34 us,
open_close_t4 12.5 / 41 us, create_unlink_t4 85 / 185 us, xfs and tmpfs alike; exec_small and mmap_fault also
~1.4x slower in the slow boots; single-thread rows unchanged.

Cause: `perfab-host.py pick` ranked physical cores by idle load only. The host (7950X) has two CCDs (L3 domains
0-7 and 8-15). Every slow batch had its two vCPUs on different CCDs (run1 L=6,8; A/B main batch 1 L=5,8); every
fast batch had both in one CCD (run2 5,7; main 2/3 5,6 and 4,5). A cache line bounced between the two vCPUs
costs ~2x across the CCD boundary, and 4 threads on 2 vCPUs bounce the shared VFS/registry/task lines all the time.
The old build looked "never bimodal" only because its batches happened to land in one CCD.

Direct proof (main image, `PERFAB_CPUS` forced, tmpfs stat_hot_t4, host shared with another lane):
same CCD (11,12) 17.9-22.9 us; cross CCD (4,12) 34.5-47.1 us, repeated twice each, ordering stable.

Fix: `perfab-host.py pick` now puts each guest (vCPUs + aux core) inside one L3 domain, L first, A preferably on
the other domain. No kernel change: lockstat over a stat_hot_t4 run showed no tracked lock contended
(RUN_QUEUE 29k acquisitions in total, ~480 contended), i.e. the stat path no longer takes a global lock.

What the fast mode still pays versus Linux (quiet runs): f2fs stat_hot_t4 8.9 us vs ~1.6 us, open_close_t4 12.5 vs
2.7, create_unlink_t4 85 vs 22 (stat_hot_t1 2.6 vs 0.78 us). The t4 excess over t1 is cross-vCPU cache-line traffic
on shared kernel state (task/fs-group Arcs, registry/PORT counters, the heap-allocated mount structures); a
next step is auditing every store on the stat path for lines shared between threads of one process.

## Bug 2: `fscore.fs=f2fs` collapsed xfs

xfs (`servers/xfs` `Knobs::from_cmdline`) and FUSE (`set_cmdline`) read the SAME `fscore.fs=` token as a whitelist:
the xfs fscore path was on only if the list named `xfs`/`all`, so `fscore.fs=f2fs` silently switched xfs back to the
legacy request path (stat_hot_t1 2.6 -> 57 us). Now xfs and FUSE are on unless the list contains `none` or `-xfs` /
`-fuse`; other names never affect them. f2fs stays opt-in (`f2fs` literal).

Regression check: `scripts/perfab/knobcheck.sh` (PERFAB_DIR, PERFAB_REPO) runs the xfs rows with and without
`fscore.fs=f2fs` and fails if stat_hot_t1 / stat_missing_t1 / open_close_t1 are more than 10% slower with the knob.
