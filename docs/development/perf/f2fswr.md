# f2fswr: f2fs / tmpfs write-side rows against Linux (2026-12-13)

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
