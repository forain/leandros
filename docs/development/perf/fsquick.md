# fsquick: stat of a missing path, and the f2fs mount lock (perf notes)

> **Historical numbers** (early December 2026). Measured on the f2fs path that has since been removed.

Plan: kdcache-plan.md step 1 (S1/S2 of kdcache-B.md). Measured with `perfab.sh --no-a --groups fs --reps 3`
on x86_64 KVM (2 vCPUs), two boots (before = main 871c75e1, after = lane/fsquick), host load average 9-12.

| row (ns per op)        | before | after |
|------------------------|-------:|------:|
| f2fs stat_missing_t1   |   6140 |  3244 |
| f2fs stat_hot_t1       |   3326 |  3314 |
| f2fs stat_hot_t4       |  23218 | 12918 |
| f2fs open_close_t1     |   4973 |  4749 |
| f2fs open_close_t4     |  40452 | 17630 |
| tmpfs stat_missing_t1  |   4803 |  5124 (not touched; noise) |
| tmpfs stat_hot_t1/t4   | 3057 / 9862 | 3039 / 10176 |
| tmpfs open_close_t1/t4 | 3397 / 11349 | 3449 / 11175 |

## stat walked three times

`sys_newfstatat` asked `VFS_STAT`, then `vfs::is_directory`, then a full `VFS_OPEN` + fstat + close. A
mount port's ENOENT/ENOTDIR/EACCES for a path under its mount is final: `stat_common` (servers/vfs) now
flags such a reply (`data[8] = 1`, only when the answer came from a mount port whose prefix is below "/" and outside /proc /sys /dev: the root filesystem's ENOENT is not final, `open` synthesises /etc/mtab, resolv.conf and friends there) and the
kernel returns it without the fallbacks. Paths on the root filesystem, VFS-synthesised /proc, /dev, /sys entries
that only `open` knows, and every other errno still take the old fallbacks. Success was already returned
early. access(2) uses `VFS_ACCESS` first and its stat fallback is not on the hot path.

## F2FS_MOUNTS

* `IoMutex` (sched/src/iolock.rs): a sleepable waiter whose owner is running on another CPU spins up to 4 us
  (preemption off, so a preempted spinner cannot leave the lock idle) before queueing. While a spinner exists
  the release (`KRawMutex::unlock_steal`) frees the lock without handing it to the head sleeper, so the
  spinner takes it with no wake and no context switch. Unfairness is bounded: after 8 consecutive such
  releases the next one hands off to the head sleeper (`MAX_STEALS`). No lost wakeup: a spinner always ends
  in `try_lock` or in the queue (`lock_class` retries `try_lock` under the mutex spinlock first), and a
  free lock with queued sleepers exists only while a spinner is counted.
* `VFS_CLOSE` of an open f2fs slot does not take the mount lock while no orphan can exist (`ORPHAN_HINT`,
  set where `ms.orphans` is pushed, cleared when all are empty): the slot is cleared in `SLOT_FAST`
  (atomic swap, one closer wins) and the close is queued in `PENDING_CLOSE_FD`; every `lock_mounts`
  applies the queue with the full `handle_close` before the request it serves. The slot id stays
  allocated until then, so it cannot be reused early. An orphan created in the race window between the `ORPHAN_HINT` check and the queueing is reclaimed only at the next `lock_mounts` (not at the close). Spinning/stealing is opt-in per mutex (`IoMutex::new_spinning`, F2FS_MOUNTS only); the steal decision is taken inside `unlock_steal` under the mutex spinlock. While an orphan exists, or 64 closes are queued,
  the locked path is used.

## Stress

`f2fstest stress DIR [SECS] [PROCS]` (runtests key `f2fsstress`): 8 processes of open/close/stat/create/
unlink on private and shared names for 60 s; a parent watchdog kills them and fails 30 s after the deadline.
