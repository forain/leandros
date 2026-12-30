# Cross-L3 effects

When the two vCPUs of a guest run on host cores that do not share an L3 cache, every cache line that both vCPUs write costs about twice as much. Rows with four threads on two vCPUs then run two to three times slower, while single-thread rows stay the same. This page says how to avoid that in a measurement, how much it costs, and which shared lines have been removed.

## What it looks like

The numbers of one boot are steady (spread below 2%), but the 4-thread rows of different boots fall into a fast and a slow group. On 2026-12-10, f2fs `stat_hot_t4` read either 8.9 µs or 34 µs for each boot, `open_close_t4` 12.5 or 41 µs, and `create_unlink_t4` 85 or 185 µs. `exec_small` and the fault rows were about 1.4 times slower in the slow boots. The slow boots were the ones whose vCPUs sat on different L3 domains of the host (a desktop CPU with two domains of eight cores).

## What to do

- `perfab-host.py pick` puts each guest, its vCPUs and the core for QEMU's other threads, inside one L3 domain, and the second guest on the other domain if it can. It reads the domains from `/sys/devices/system/cpu/cpu*/cache/index3/shared_cpu_list`.
- When you set `PERFAB_CPUS="a0 a1 aux l0 l1 aux"` by hand, keep each guest inside one domain.
- To measure the effect itself, boot a guest across two domains and move one vCPU thread while it runs: `taskset -cp <cpu> <tid of "CPU 1/KVM">`. No reboot is needed between the two cells.

## How much it costs

Measured 2026-12-11, ns for each operation and thread, median of 3, host shared with other work (about 10% noise). These numbers are older than the typed stat and open paths, so read the ratios, not the times.

| Row | Cross-L3 | Same L3 | Ratio |
|---|---:|---:|---:|
| tmpfs `stat_hot_t4` | 7919 | 5207 | 1.5 |
| tmpfs `open_close_t4` | 19119 | 8242 | 2.3 |
| f2fs `stat_hot_t4` | 17486 | 7188 | 2.4 |
| f2fs `open_close_t4` | 20325 | 9137 | 2.2 |
| tmpfs `stat_hot_t1` | 2332 | 2364 | 1.0 |

Linux on the same cores loses 1.1 to 1.5 times. The aim is 1.5 or less; only tmpfs `stat_hot_t4` reaches it. The f2fs rows are noisy (three repetitions of `stat_hot_t4` ranged from 11 to 20 µs).

## Shared lines that were removed

Before this work the penalty was 3.4 times for tmpfs `stat_hot_t4` (41 µs against 12 µs) and 3.7 times for f2fs.

| What bounced | What replaced it | Switch |
|---|---|---|
| The global slab lock and two or three shared counters for each allocation and free: 56% of the cycles of a tmpfs stat | Per-CPU magazines and per-CPU accounting in `mm::slab` | `mm.mag=0` |
| The run-queue lock, taken three to five times for each stat or open to read root, cwd, namespaces and credentials | A published copy of these values in each task slot, read under the slot's own lock (`sched/src/fsctx.rs`). Holds of the run-queue lock for each stat: 3.0 to 0.00, measured with `/proc/rqhold`. A tick checker compares each copy with its task and counts `fsctx_miss`, which must stay 0. | `sched.fsctx=0` |
| Diagnostic counters: the hold census of the lock watch, one line for the holder bytes of all tracked locks, the statistics of a `Serve` | Per-CPU or padded counters | |
| The dentry and inode cache buckets on every walk | A per-CPU cache of lookup results in fscore, valid by generation counters; the per-call context of the VFS is sharded by pid | |
| Sleeping on the f2fs mount lock, whose holder on the other L3 keeps it longer than the old spin time | `IoMutex` spins for 25 µs (`SPIN_NS`) before it queues | |
| The table of open file descriptions and `Serve.files` | 8 shards each, chosen by CPU ([Fast stat and open paths](vfast.md)) | |

## What is left

- The port table's spin lock is taken once for each stat on the message path.
- Servers built as modules call the spin-lock accounting hook `kapi_spin_held` through a pointer on every lock and unlock.
- Every f2fs operation takes the one f2fs mount lock; see the slow spots in [File-system baseline](fs-baseline.md#known-slow-spots).
- The single-field getters of a task (`strict_links()`, `rlimit_of`, `fsuid_of` and their like) still take the run-queue lock; they are not on the stat or open path.

To find more shared lines, profile the guest kernel from the host while a 4-thread row runs across two domains; the command is in [Performance notes](README.md#profile-of-the-guest-kernel-from-the-host). Count lock acquisitions for each operation from two reads of `/proc/lockstat` and `/proc/rqhold`.
