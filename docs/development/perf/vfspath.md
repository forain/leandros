# vfspath lane vp1 (vfscontend, 2026-12-12): contention removal on the stat/open path

Design: orch/designs/vfspath.md (layer B). Measured in-guest on x86_64 KVM, 4 vCPUs on distinct physical host cores
(perfab `up --no-a`, `ec2bench fs <case> <dir> 3`), ns per op per thread, median of 4 interleaved boots (base, new,
base, new, ...); host load ~6 (other lanes), so +-5 % is noise.

| row (tmpfs / f2fs /home) | base | after vp1 |
|---|---|---|
| stat_hot t1 | 1350 / 1287 | 1247 / 1162 |
| stat_hot t4 | 1606 / 1454 | 1605 / 1338 |
| stat_missing t1 | 1538 / 1350 | 1487 / 1371 |
| open_close t1 | 1974 / 2112 | 1967 / 2076 |
| open_close t4 | 3170 / 4279 | 3549 / 4128 (tmpfs spread 3168-3792 vs base 3090-4811: noise) |
| getppid t1 | 131 / 134 | 134 / 131 |
| getppid t4 | 368 / 343 | 318 / 339 |

Kept (B2, B3, B6):
* `mnt::orphan_take_unused` loads `ORPHAN_DIRTY` before the swap (no global write per stat/open/unlink).
* `fscore::serve` SERVES: the `spin::RwLock<Vec>` + `Arc` clone is a pointer-swapped table read under the same
  per-CPU reader-epoch scheme as `registry::Registry` (2 RMWs on the reader's own line instead of 4 on shared
  lines). `serve::with_serve`/`with_direct` borrow the `Serve`; memfs, procfs and the f2fs `route` dispatch use it
  (no Arc clone). Writers (register/unregister, mount/umount) wait at most ~4M spins for readers and leave the old
  table on a retire list otherwise (a reader may sleep in a long I/O call). The `Arc<Serve>` is NOT stored in the
  registry `Mount`: Serve registration and `Registry::add` are separate calls in 20+ places in a different order per
  filesystem, so one snapshot would need a second publish protocol; the table keeps its own epoch instead.
* `resolve_ns` borrows root/cwd (`sched::with_fs_ctx`) instead of cloning both `Arc`s (the cwd `Arc` is shared by
  all threads of a process). The output buffer is allocated before (the closure runs with IRQs off); a context
  that does not fit is retried with the exact size.

Dropped (B1): spreading `LAST_SYSCALL`/`LAST_SYSCALL_FRAME` slots over cache lines changed nothing measurable.
`CUR_SYSCALL` was already one cache line per CPU.

Finding: `getppid` t4 is about 2.5x t1 and is NOT the syscall prologue. Only the thread-group leader has the
lock-free `SLOT_PPID` mirror; the 3 non-leader bench threads take `RUN_QUEUE` (`sys_getppid` fallback
`task_ppid(current_tgid())`). A lock-free leader-ppid lookup for threads is the fix; it needs reparent updates for
thread slots (`runqueue::note_ppid`), so it is left for its own lane. The design's `getppid_t4 <= 1.2x t1` gate
stays open. The old estimates of the design (hop 9: +150-400 cycles for `ORPHAN_DIRTY.swap`, hop 11: +300-800 for
SERVES) are not visible at 4 threads on this host: stat_hot t4/t1 is only 1.2-1.3x, and the whole t4 stat gate
(<= 2200 tmpfs, <= 2600 f2fs) was already met by the base (1606 / 1454) in this 4-vCPU setup.

New bench rows: `ec2bench fs getppid1|getppid4 <dir> <secs>` (also in perfab's fs group).
