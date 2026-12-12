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
* `fscore::serve` SERVES: the `spin::RwLock<Vec>` is a pointer-swapped table read under a per-CPU reader epoch
  (two RMWs on the reader's own line); `get`/`has`/`all`/`with_direct` hold the epoch only for the table lookup
  and clone the `Arc` (review 2026-12-12: an epoch held across `Serve::handle` stalled every f2fs umount, because
  `f2fs::unmount` holds the F2FS_MOUNTS IoMutex while `unregister` waits for readers and every f2fs op takes the
  same mutex; a reader that sleeps also leaks its counter if a group kill reaps it, `kill_next_group_member` only
  defers members holding a sleeping kernel lock). So no reader ever blocks, `with_serve` is gone, and
  `update` is a proper two-phase grace period: flip the epoch, wait for the readers of the closed parity, twice;
  readers that start later count in the other parity and never delay a writer. A debug assert against
  register/unregister from inside a reader is moot (the table closure takes no user code).
  The `Arc<Serve>` is NOT stored in the registry `Mount`: Serve registration and `Registry::add` are separate calls
  in 20+ places in a different order per filesystem.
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

blkpgtest (suite blkpgreg) now also unmounts the f2fs volume while a child does stat/open/read on it and prints
`umount under stat/read load: worst call N us`; it fails above 100 ms.
