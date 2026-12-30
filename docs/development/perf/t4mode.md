# t4mode: bimodal 4-thread rows and the fscore.fs=f2fs xfs collapse (2026-12-10)

> **Historical numbers** (2026-12-10). The lesson about placing both vCPUs on one L3 domain still holds.

## Bug 1: bimodal t4 rows per boot = host placement, not the kernel

Symptom (quiet Linux comparison on main 766ad527): per perfab boot, f2fs stat_hot_t4 was either ~8.9 us or ~34 us,
open_close_t4 12.5 / 41 us, create_unlink_t4 85 / 185 us, xfs and tmpfs alike; exec_small and mmap_fault also
~1.4x slower in the slow boots; single-thread rows unchanged.

Cause: `perfab-host.py pick` ranked physical cores by idle load only. The host (7950X) has two CCDs (L3 domains
0-7 and 8-15). Every slow batch had its two vCPUs on different CCDs (run1 L=6,8; A/B main batch 1 L=5,8); every
fast batch had both in one CCD (run2 5,7; main 2/3 5,6 and 4,5). A cache line bounced between the two vCPUs
costs ~2x across the CCD boundary, and 4 threads on 2 vCPUs bounce the shared VFS/registry/task lines all the time.
The old build looked "never bimodal" only because its batches happened to land in one CCD.

A/B with vCPUs pinned (main 2c0024f2 image vs 057c6d3c, f2fs legacy path, ns/op, host shared with other lanes so
absolute numbers are noisy; same-L3 = cpus 13,14 / cross = 6,14; Linux guest pinned the same way):

| row | main same | main cross | old same | old cross | Linux same / cross |
|---|---:|---:|---:|---:|---:|
| f2fs stat_hot_t4 | 9872 | 34609 | 22002 | 40458 | 1773 / 2017 |
| f2fs open_close_t4 | 13608 | 42714 | 38363 | 67265 | 2939 / 4319 |
| tmpfs stat_hot_t4 | 13433 | 41156 | 9846 | 27073 | 1619 / 1897 |
| tmpfs create_unlink_t4 | 48455 | 142782 | 20697 | 60747 | 9955 / 12432 |

So BOTH builds slow 1.8-3.5x across L3 domains (Linux 1.1-1.5x): it is real cache-line bouncing on shared hot lines
in our syscall/fs path, not only a harness artefact. The harness fix makes measurements reproducible; the bouncing
lines are NOT yet identified (pcsample cannot see kernel time, syscalls run IRQs masked; guest lockstat shows no
tracked lock contended). Next: `perf kvm`/host perf on the pinned vCPU threads with a kallsyms from target/final-x86_64/kernel
(needs a core not shared with another lane), then per-CPU or read-mostly the hot lines. Suspects: fscore Serve stats
(`stats.dhit/ihit` fetch_add on a shared line per lookup), dcache/icache bucket spin locks (one bucket for a hot path),
registry/PORT state, task/fs-group Arc refcounts. Also seen: tmpfs create_unlink_t4 same-L3 main 48 us vs old 21 us
(memfs lane 14 regression).

Direct proof (main image, `PERFAB_CPUS` forced, tmpfs stat_hot_t4, host shared with another lane):
same CCD (11,12) 17.9-22.9 us; cross CCD (4,12) 34.5-47.1 us, repeated twice each, ordering stable.

Fix: `perfab-host.py pick` now puts each guest (vCPUs + aux core) inside one L3 domain, L first, A preferably on
the other domain. Lockstat over a stat_hot_t4 run showed no tracked lock contended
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

The script that guarded this (`scripts/perfab/knobcheck.sh`, xfs rows with and without the option) is gone: f2fs is
always served by fscore now, no `f2fs` name is read from the option any more, and xfs never read it as anything.
