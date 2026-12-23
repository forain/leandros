# xl3: cross-L3 cache-line bouncing on the syscall / fs path (2026-12-10)

> **Historical numbers** (2026-12-10). The profiling method is still valid.

Evidence from lane t4mode: with a guest's two vCPUs on different L3 domains (host 7950X, CCD 0-7 / 8-15) our
4-thread stat/open rows were 1.8-3.5x slower than same-L3 (Linux 1.1-1.5x). Goal: find the shared written lines.

## Method (works, reusable)

* Guest booted by `scripts/perfab/perfab.sh --no-a --groups fs up` with `PERFAB_CPUS="0 1 2 7 15 6"` (cross: vCPUs
  on host cpus 7 and 15). Same-L3 = `taskset -cp 5 <tid of "CPU 1/KVM">` on the live guest (no reboot).
* Rows run by hand in the guest: `EC2BENCH_ALLOW_WRITE=1 /tmp/ec2bench fs stat_hot4 /mnt/... 3` after mounting the
  f2fs NVMe / a tmpfs (what perfab-guest.sh does).
* **Profile that sees guest kernel time**: `perf kvm --guest --guestkallsyms=<nm of target/final-x86_64/kernel,
  t/T/d/D/b/B/r/R lines> --guestmodules=/dev/null record -e cycles:HG -c 200000 -C 7,15 -- sleep 5`, then
  `perf kvm ... report --stdio --sort sym` and bucket the guest addresses with `nm -n` (Rust symbols have
  hashes; fold to the last path components). Plain `cycles:G` and IBS (`ibs_op//`) give only host kvm.ko addresses or
  skid after VM exits; `cycles:HG` through `perf kvm --guest` is the one that works.
* Per-stat counts of lock acquisitions: delta of `/proc/lockstat` and `/proc/rqhold` around one row.

## What the profile showed (tmpfs stat_hot_t4, cross-L3, before)

slab alloc/free/account 56 %, fscore `Serve::iview` 6 %, tracked-lock lock/unlock 3-10 %, lockwatch census, vfs
callctx. f2fs (legacy path): TrackedMutex 12 %, monotonic_ns 7 % (lockwatch stamps), the F2FS_MOUNTS sleeping lock
parked on 36 % of the stats, and ~8.5 RUN_QUEUE holds per stat.

## Fixes (one commit each) and numbers

ns per op per thread, 4 threads on 2 vCPUs, cross-L3 / same-L3 (host shared with other lanes: +-10 % noise):

| row | start | sched gates | slab magazines | percpu counters | lookup cache + callctx shards | spin 25 us (final) |
|---|---|---|---|---|---|---|
| f2fs stat_hot_t4 | 31800 / 8500 | 24700 / 8600 | 19700 / 8000 | 17000 / 8600 | 21000 / 8300 | 18100 / 8800 |
| f2fs open_close_t4 | - / - | 39000 / 12600 | 34500 / 11700 | 31600 / 11500 | 31200 / 11300 | 20000-25000 / 8300-12400 |
| tmpfs stat_hot_t4 | 41000 / 12000 | 42300 / 11950 | 16300 / 6800 | 13300 / 6600 | 9300 / 5400 | 9300 / 5700 |
| tmpfs open_close_t4 | - / - | 53000 / 15100 | 28600 / 10050 | 25000 / 9800 | 22400 / 9000 | 23200 / 9000 |

1. `sched`: userns_of / mntns_of / root_arc_of / set_strict_links(false) skip the RUN_QUEUE hold while no
   non-initial namespace / root / strict flag exists (sticky flags). Helps a plain boot; a guest that has ever used a
   chroot or a user namespace (the ssh session here) falls back to the old holds.
2. `mm::slab`: per-CPU magazines (`busy` try-lock slot as the buddy pcp lists) and per-CPU live-object accounting. One
   global `CACHES` spin lock plus 2-3 shared counters per alloc/free was the biggest bouncer. `mm.mag=0` restores the
   global path; `mag_drain_all` runs from `pcp_drain_all`.
3. Per-CPU/padded diagnostics: lockwatch hold census + TASKS row per CPU, one cache line per tracked-lock id for the
   holder byte (all ids shared one line), fscore `Serve` stats sharded, slab accounting without RMW.
4. fscore per-CPU `lookup_child` result cache validated by a generation (`cgen`) bumped at every dcache/icache change
   (invalidation, iput, dput); only never-expiring local entries without ACL. vfs `CALLCTX` sharded by pid.
5. `IoMutex` adaptive spin 4 -> 25 us: a cross-L3 hold of the f2fs mount lock outlasts 4 us.

Result: cross/same penalty tmpfs stat 3.4x -> 1.6x, f2fs stat 3.7x -> 2.1x; same-L3 absolute numbers improved too
(tmpfs stat 12.0 -> 5.7 us). Target (<= 1.5x) not yet met.

## Still open (next steps)

* RUN_QUEUE is still taken ~5x per stat (`current_fs_ctx`, `cred_snap_of`, `root_arc_of`, `userns_of`, kwait park of
  the f2fs mount lock): lock-free per-task fs/cred snapshot (generation counter bumped by every writer: setuid family,
  chroot, chdir, setns, unshare, exec, exit/pid reuse) would remove them. Also `Arc` clones of root/cwd per call.
* f2fs legacy path serialises every op on F2FS_MOUNTS (hold ~3 us same-L3, ~10 us cross-L3): the real fix is moving
  f2fs to fscore (`fscore.fs=f2fs`).
* PORT_TABLE spin lock (1 hold per stat), `kapi_spin_held` hook, `monotonic_ns` stamps in the RUN_QUEUE census
  (two `rdtsc` per hold) remain.

## Follow-up (lane credsnap, 2026-12-11): lock-free per-task fs / credential snapshot

Measured in the guest with `/proc/rqhold` (holds per op) after one `unshare -r` + `chroot` (the sticky gates then
no longer help):

| row | RUN_QUEUE holds per op before | after |
|---|---|---|
| tmpfs / f2fs `stat_hot1` | 3.0 (`current_fs_ctx`, `root_arc_of`, `cred_snap_of`) | 0.00 |
| tmpfs `open_close1` | ~5 (the 3 above, measured; +2 `umask` and `netns_of` seen after step 1) | 0.01 |

Design (`sched/src/fsctx.rs`): every task slot owns a published copy of root, cwd, mount / net / ipc namespace ids,
umask and the whole `CredSnap` (uids, gids, groups, user namespace, capability sets). The reader is the running
task: it finds its slot through the per-CPU `CURRENT_SLOT`, takes the slot's own spin lock (IRQs off, a line private
to the CPU the task runs on) and clones the `Arc`s / copies the values out. No RUN_QUEUE, no shared line. Writers
keep RUN_QUEUE as the authority: every site that changes a mirrored `Task` field calls `fsctx::publish(t)` right
after, still under RUN_QUEUE (order RUN_QUEUE -> cell): chdir / chroot / pivot rebase (`for_fs_group`, so CLONE_FS
threads see it), umask, the set*id family (`commit_id_change`), setgroups, exec ids, capset / prctl caps, unshare /
setns (`ns::join`, `unshare_user`, `unshare_flat`, `swap_mntns`); a new task publishes in `slot::on_insert`, and
`on_remove` drops the cell's clones. Credentials stay per thread (the cell of the calling thread), cwd / root are
shared through the existing `fs_id` group. Reclamation is trivial: the cell owns its own `Arc` clones, taken and
dropped under the cell lock, and a reader clones under that lock, so nothing it holds can be freed under it; a
replaced `Arc` is dropped after the cell lock is released.

Safety net: the tick checker (`slot::scan_check` -> `fsctx::check`) compares each cell with its task, heals it and
counts `fsctx_miss` (`/proc/rqhold`, `# percpu` line; the first 8 misses log `[fsctx] stale cell ... pid=N` on the
serial console). It stayed 0 over ns / mnt / vfs / idmap / nsrun / svc / chroottest / sudotest / proctest / memfs /
ksync. `sched.fsctx=0` on the kernel command line restores the RUN_QUEUE readers (A/B switch).

Also: vfs open no longer evaluates `netns_of(pid)` (one RUN_QUEUE hold) for every path, only under
`/proc/sys/net/`.

Numbers (ns per op per thread, median of 3, `PERFAB_CPUS="0 1 2 7 15 6"` cross-L3 = vCPUs on host cpus 7 and 15,
same-L3 = vCPU 1 moved to host cpu 5; host shared with other lanes, +-10 %), before -> after:

| row | cross-L3 | same-L3 |
|---|---|---|
| tmpfs stat_hot_t1 | 2531 -> 2332 | 2455 -> 2364 |
| tmpfs stat_hot_t4 | 9978 -> 7919 | 5594 -> 5207 |
| tmpfs open_close_t1 | 3623 -> 3261 | 3533 -> 3377 |
| tmpfs open_close_t4 | 23423 -> 19119 | 8913 -> 8242 |
| f2fs stat_hot_t1 | 2507 -> 2331 | 2414 -> 2322 |
| f2fs stat_hot_t4 | 13322 -> 17486 (3 reps 11-20 k) | 7605 -> 7188 |
| f2fs open_close_t1 | 3701 -> 3408 | 3540 -> 3350 |
| f2fs open_close_t4 | 20101 -> 20325 | 7743 -> 9137 (noisy) |

tmpfs cross/same penalty: stat_t4 1.78x -> 1.52x, open_close_t4 2.63x -> 2.32x. f2fs t4 rows are dominated by the
legacy `F2FS_MOUNTS` lock (below) and by host noise, they did not move. Removing the holds saves ~200-300 ns per
op single-threaded (the old holds were uncontended there); the gain is in the contended 4-thread rows.

Still open: the f2fs legacy path (F2FS_MOUNTS) and PORT_TABLE, slab accounting; the same-L3 4-thread rows are still
~3x Linux. `strict_links()` and the `rlimit_of` / `fsuid_of` style single-field getters keep their RUN_QUEUE hold
(not on the stat / open path).
