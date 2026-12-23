# pathframe: framing cost of a path syscall (perf notes)

> **Historical numbers** (early December 2026, noisy host). Later changes replaced parts of this path ([typed open](vfastopen.md), [stat memo](vfast.md)).

Plan: kdcache-plan.md step 2 (S3 of kdcache-B.md, credsnap + portdirect of kdcache.md). Measured with
`perfab.sh --no-a --groups fs --reps 3` on x86_64 KVM (2 vCPUs), before = lane/fsquick 004c0f69, after = this
branch, same boot type, host load average 10-12 (noisy: IQRs overlap on several rows).

| row (ns per op)         | before | after | ratio |
|-------------------------|-------:|------:|------:|
| f2fs stat_hot_t1        | 3298 | 3095 | 0.94 |
| f2fs stat_hot_t4        | 12774 | 11687 | 0.91 |
| f2fs stat_missing_t1    | 3265 | 3038 | 0.93 |
| f2fs open_close_t1 / t4 | 4713 / 16114 | 4300 / 16625 | 0.91 / 1.03 |
| f2fs create_unlink_t1 / t4 | 18670 / 103191 | 18896 / 144167 | 1.01 / 1.40 (IQR 123k-184k, noisy; see below) |
| tmpfs stat_hot_t1 / t4  | 3056 / 10597 | 2965 / 9886 | 0.97 / 0.93 |
| tmpfs stat_missing_t1   | 5234 | 4622 | 0.88 |
| tmpfs open_close_t1 / t4 | 3566 / 11664 | 3532 / 10641 | 0.99 / 0.91 |
| tmpfs create_unlink_t1 / t4 | 6285 / 21603 | 5698 / 19454 | 0.91 / 0.90 |
| xfs stat_hot_t1 / t4    | 3066 / 11201 | 2879 / 13523 | 0.94 / 1.21 (IQR 12.3k-15.4k) |
| xfs open_close_t1 / t4  | 4317 / 15018 | 3756 / 14020 | 0.87 / 0.93 |
| xfs stat_missing_t1     | 2782 | 2675 | 0.96 |

## What changed (one commit each)

1. `sched::cred_snap_of` / `CredSnap`: `cred_of` and `real_cred_of` read fsuid/fsgid/groups/userns/caps under ONE
   run-queue hold (was fsids_of + groups_of + userns_of + caps_of (+ euid_of) = 4-6 holds per permission check).
   Semantics unchanged: the same fields, a consistent snapshot instead of several separate reads.
2. `mnt::mount_at` returns at once while no alias and no self-bind exists (`ACTIVE` + new `SELF_N`);
   `callctx_get` skips its lock while `CALLCTX` is empty.
3. `port::call_direct`: `vfs::call_port` calls a direct handler with one PORT_TABLE hold (was `send` +
   reply `send` + `recv_as` = three) and needs no reply port; real IPC queue ports take the old path.
4. `fscore::Registry::read`: per-CPU, cache-line padded reader counters (the decrement uses the CPU recorded at
   the increment; the writer sums all CPUs).
5. `MOUNT_FDREFS` sharded 64 ways by (port, file_id) (open/close lock and scan one short shard).
6. `sched::current_root_arc` takes no run-queue hold until the first `set_root` of any task (sticky `ANY_ROOT`).

## Not done

* A true lock-free per-task snapshot with a generation counter bumped by every writer (setuid family, chroot,
  setns, ...): the single-hold `CredSnap` removes most holds with no new invalidation protocol; the remaining holds
  are `current_fs_ctx` (one, for root+cwd+mntns) and `cred_snap_of` (one). Next step if lockstat still shows RUN_QUEUE.
* One user-path copy per syscall (kernel `copy_user_path`, `rewrite_one`, `stat_common_inner` each read it):
  needs a change of the message ABI between the syscall and the VFS; left for the cache lane (phc/kfaststat).
* `/proc/lockstat` acquisitions per stat were not measured (no `sched.prof=1` run).
