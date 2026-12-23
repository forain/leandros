# f2fswr: f2fs / tmpfs write-side rows against Linux (2026-12-13)

> **Historical numbers** (2026-12-13). The findings explain the design; take new numbers before quoting any.

Rows (score L/A, below 1 = behind) from perfab 2026-12-13 on main b222cb484: fs_f2fs write_fsync_4k 0.36, create_unlink_t4 0.39,
copy_file_range 0.62, copy_rw 0.69; fs_tmpfs create_unlink_t4 0.64, write_fsync_4k 0.69.
Method: perfab `--groups fs --cases "fs_f2fs fs_tmpfs"`, 3 reps interleaved L/A, medians, host load 3-4 (quiet); single rows by hand over ssh
(`ec2bench fs <row> /mnt/t 2`), `perf kvm --guest` with the kernel's `nm -n` as guestkallsyms for profiles.

## write_fsync_4k: not a code regression

The 12-13 report's 8.7-9.9 ms (L) against 3.1-4.3 ms (A) was host flush latency under load 5-11 (other lanes' guests share the
host NVMe/XFS); on a quiet host L measures 2.2-2.3 ms and A 0.9-2.6 ms (A varies 3x between boots). No commit between
47ab90da and b222cb484 touches the roll-forward fsync path (`durable::fsync_rf`) or the device calls it makes.
Per fsync L issues (diskstats, 892 fsyncs): 3.03 write commands, 32.6 sectors (data 1 block, node chain, own record) and
**two flushes**: data, flush, chain + record, flush. Linux f2fs issues the data and node writes and one flush (flush merge). A
write costs 40-70 us, a flush about 0.7-1 ms on this host, so the second flush is the whole gap. Not changed: the flush between
the data and the record is what keeps a record from becoming valid before its data (Linux accepts that window; we keep the
stricter order, "durable on return" is identical either way). Opt-in candidate: one flush after data, chain and record when the
hazard is acceptable.

## create_unlink (f2fs)

Profile of create_unlink_t4: `lock_mounts` spin 7.4 %, `monotonic_ns` 6.8 %, `inode_get_blkaddr` 4.2 %, `inline_xattr_bytes` 2.5 %.
- `act_set` (runs at every F2FS_MOUNTS acquisition) read the clock and rewrote five shared statics each time: now no clock read for
  the plain "holds the lock" state (age = the lock's own hold time) and a store only when the value changed.
- Unlink freed the 923 inline address slots through `inode_get_blkaddr` (base, end and the inline xattr size recomputed per slot):
  now one base read and zero slots skipped.
5.0 acquisitions of F2FS_MOUNTS per create+unlink (t1 and t4); t4 waits on 56 % of them while the lock is held 33 % of the time:
cross-vCPU line traffic on the remaining shared state (see t4mode.md), not the lock hold time.

## copy_rw / copy_file_range (f2fs)

Both are one 64 MiB write loop plus fsync; `copy_file_range` is the in-kernel generic read/write (no `Remap`/`FsCopy` on f2fs), so
both run at the write-back speed. fsync is 5 ms of ~100: the write phase is the checkpoints the writer triggers (pressure and
throttle), and their data writes went out as 30-block (120 KiB, one USB MSC command) requests, one at a time. On NVMe and virtio-blk
a checkpoint's data runs are now up to 256 blocks (1 MiB, `NVME_RUN`) and one request, so the driver keeps ~2 commands in flight.

### Run size vs. mount-lock stall (lane f2fsstall, 2026-12-13)

The first cut used 1024 blocks (4 MiB). The checkpoint holds the mount lock across a request, and `f2fsatomictest` (throttled root disk,
readers probing while a 100 MiB write checkpoints) went 20-200 ms -> 680/740 ms locally and 2190/2890 ms in the loaded merge queue
(gate 2000). Bisect (x86_64 KVM, worst probe over runs): main a9bf31c1 (1024) 740, 680, 40 ms; `NVME_RUN`=30 (old behaviour; the act_set change
stays) 10, 50, 260, 270; 128: 130, 160, 80; 256: 210, 160, 170. So the run size, not act_set, is the cause. Copy MB/s (perfab L, medians of 3,
copy_file_range / copy_rw): 30 blocks 636 / 649 (doc above), 128 681 / 687, 256 770 / 825, 1024 800 / 782 (lane f2fswr numbers). 256 is kept.

## Numbers (medians of 3, perfab L/A, host load ~3.5)

| row | before L / A | score | after L / A | score |
|---|---|---|---|---|
| fs_f2fs copy_file_range MB/s | 636 / 1235 | 0.51 | 800 / 1277 | 0.63 |
| fs_f2fs copy_rw MB/s | 649 / 1138 | 0.57 | 782 / 1194 | 0.65 |
| fs_f2fs create_unlink_t1 ns | 15122 / 11576 | 0.77 | 11559 / 12149 | 1.05 |
| fs_f2fs create_unlink_t4 ns | 74026 / 23574 | 0.32 | 63836 / 23689 | 0.37 |
| fs_f2fs write_fsync_4k us | 2262 / 1360 | 0.60 | 2287 / 1353 | 0.59 |
| fs_tmpfs create_unlink_t1 ns | 7951 / 4728 | 0.59 | 7972 / 4740 | 0.59 |
| fs_tmpfs create_unlink_t4 ns | 19077 / 9812 | 0.51 | 19100 / 9674 | 0.51 |

## Open

- tmpfs create_unlink: `kapi_spin_held` 10 %, `Serve::lc_get`/`iview_x` 14 % (the per-CPU lookup cache is invalidated by the cache
  generation every create/unlink), `lookup_child` 4 %; t1 already 1.7x Linux's time.
- f2fs t4 still 2.7x Linux: 5 mount-lock acquisitions per op, cache-line traffic between vCPUs.
- write_fsync: the second flush (above); chain and record could be written as two commands in flight (3 % of the time).


## cu4 (2026-12-13): the t4 convoy and the per-CPU component cache

Profile of f2fs create_unlink_t4 (guest `[fslock]` window + spin-outcome counters, 5 s of the row): 807k F2FS_MOUNTS acquisitions
in 5 s, **70 % of them queued and slept** although the lock was held only 15 % of the time. Why: `IoMutex::spin_acquire` only
spins while the owner runs on another CPU. When a release found no spinner it handed the lock to the head sleeper; from then on
the owner was a sleeper that had not run yet (wake-up IPI + switch in a VM, tens of us), every arriving CPU saw "owner not
running", queued behind it, and every release handed the lock to the next sleeper: a convoy, one wake-up latency per
acquisition (spin outcomes: 939k "owner not running", 390k spin-got, 8k timeout). t4 throughput (50k pairs/s) was BELOW t1 (74k).
- Fix 1 (`KRawMutex::reclaim_handoff`, `IoMutex::reclaim`): a spinning-enabled IoMutex takes back a lock that was handed to a
  sleeper which has not run (the grantee goes back to the head of the queue, woken by the next release), at most `MAX_STEALS`
  times in a row. After: 0.25 % of acquisitions queue, t4 80 -> 46 us per pair in the same boot. Per create+unlink pair there are
  3.1 acquisitions (with_mount 2.5, `inode_by_port` 0.6); two are the create and the unlink themselves.
- Fix 2 (fscore `Serve`): the per-CPU `lc` component entries were valid by the single mount-wide `cgen`, bumped by every
  create/unlink/drop_inode, so every walk component of the next op went through the shared dcache/icache bucket locks. Component
  entries are now valid by two generation shards, `ngen[h(dir,name)]` (moved by `inval_entry`) and `igen[h(ino)]` (moved by
  `drop_inode`/`inval_inode`, before and after the removal); `cgen` still validates the whole-path (`PC_KEY`) and root entries, so
  negative path entries die exactly as before, and `bump_ns_gen`/epoch still kills everything. Test:
  `servers/fscore/tests/serve_walk.rs::component_cache_follows_unlink_and_create` (an unlinked name is ENOENT on a warm cache,
  the sibling still answers, a re-created name resolves to the new inode, never the old one).
- Not done: refreshing the parent directory's attributes from the op result instead of `drop_inode(parent)` (needs an ordering
  rule against two threads in one directory; a "times dirty" flag on the cached entry, usable by permission checks only, is the
  candidate), tmpfs memfs `st` lock (one lock per mount; getattr/create/unlink each take it).

Numbers (perfab fs rows, 5 reps interleaved, host load 6-10, so IQRs are wide; before = the 3-rep run on the unmodified tree
of this lane at load ~5):

| row | before L / A | score | after L / A | score |
|---|---|---|---|---|
| fs_f2fs create_unlink_t4 ns | 76261 / 29863 | 0.39 | 38094 / 31983 | 0.84 |
| fs_f2fs create_unlink_t1 ns | 12087 / 16307 | 1.35 | 14422 / 15756 (3-rep run: 12930 / 14585) | 1.09 (1.13) |
| fs_tmpfs create_unlink_t4 ns | 19767 / 12134 | 0.61 | 18692 / 10951 | 0.59 (3 reps: 20931 / 10773, 0.51) |
| fs_tmpfs create_unlink_t1 ns | 8141 / 6400 | 0.79 | 7848 / 6009 | 0.77 (3 reps: 7673 / 5185, 0.68) |

### cu4b (2026-12-13): reclaim starvation bound (review fix)

Review found `reclaim_handoff` unbounded per waiter: `unlock_steal` zeroed `steals` when it handed the lock to sleeper S, so
the next arrival could reclaim S again, every time (and the forced anti-starvation hand-off was itself reclaimable). Fix:
`WaitNode.reclaims` counts takebacks per waiter, `reclaim_handoff` refuses at `MAX_RECLAIMS` (3), and the forced hand-off
(steal budget spent) saturates the counter so it sticks. KTEST_IOM gained a 2 s, 4-thread, no-msleep hammer asserting
wait_max < 10 ms and each thread >= 1/10 of the mean share. x86_64 KVM: unbounded reclaim (0a94f2b6 behaviour) wait_max
50.4 ms, per-thread 178-205k; with the bound 0.31 ms, 172.5-173.0k each. (The old code passed a 100 ms bound, so the test
threshold is 10 ms.) perfab create_unlink ns/op, median of 5, host load 3-5: f2fs t1 / t4, tmpfs t1 / t4:
main a9bf31c1 11487 / 67042, 8095 / 19458; unbounded reclaim 11269 / 34456, 7434 / 17795; bounded 10932 / 40341, 7564 / 17402.
f2fs t1 is below main; t4 keeps most of the convoy win (the bound costs ~15 % of it for the fairness).
