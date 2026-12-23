# vfastopen: typed kernel open + cheaper close (lane vp5, 2026-12-12)

> **Historical numbers** (2026-12-12). `vfs.fastopen=0` still turns the typed open off for a new comparison.

Base: main bf2cc3b9. x86_64 KVM, 4 vCPUs, `ec2bench fs CASE DIR 2`, median of 3 (one boot), ns/op, host load ~8-10 (other lanes + farm).
tmpfs = `mount -t tmpfs /mnt/t`, f2fs = /home. "before" = the same kernel with `vfs.fastopen=0` (the typed open off).

## What landed

* `open`/`openat` (kernel `sys_openat` -> `open_fast`, the twin of `stat_fast`): one stack path copy + `normalize_stack`,
  `alias::translate_plain` (alias translation and the ns-0 mount id in ONE pass over the alias table, `None` for a self bind
  or an enforced-flag mount), then `vfs::op::open`: the gates of `vfs::op::stat` plus inotify/fanotify armed, bpf-cgroup device
  hooks, then `Serve::open_direct` and the descriptor install of `handle_open`'s tail. Only plain flags (access mode,
  O_CLOEXEC, O_NOFOLLOW, O_DIRECTORY, O_NONBLOCK, O_NOCTTY, O_APPEND, O_LARGEFILE) of an existing regular file or directory on a
  served mount. Errors, FIFOs, device nodes, links, O_CREAT/O_TRUNC/O_EXCL/O_PATH/O_TMPFILE, /dev /proc /sys, tmpfs pool paths,
  jail, mount namespace, dirfd-relative, long paths all return before any side effect and the general path redoes the call
  (permission checks are `open_direct`'s own `mayl`, nothing new). Knob `vfs.fastopen=0` turns it off.
* Verify: `vfs.fast=2` also runs the general open for every fast one (same file kind and mount, same flags, same fstat bytes),
  closes the second fd and counts a difference as a `vfast` mismatch (`[vfast] OPEN MISMATCH <path>` on the serial console).
* Descriptor install: `ofd::alloc_mnt` (description + mount reference in one lock round), the per-object reference
  (`tmp_fdref_inc`) taken before the table lock (`FdVec::set_counted`), so the per-process table lock covers only the slot write.
* Close: `FdVec::clear_counted` + `mount_fdref_dec` (the reference drop happens after the table unlock and its result replaces
  the second `mount_referenced` shard lookup), `Serve::close_direct` one files-lock round instead of two, POSIX-lock tables
  skipped while no record exists (`LOCKS_LIVE`: close took the global `LOCKS` lock twice and scanned it).
* `Serve.files` (the open-file table) is 8 cache-line padded shards, file id = `shard << 16 | slot`; an open picks its CPU's shard,
  every later access finds the shard from the id.
* f2fs: the per-open errseq `since` map is only touched when a sample is non-zero (an absent entry reads 0).

## Profile (rdtsc stamps, tmpfs t1, cycles/op, TSC ~4.5 GHz; removed again)

open: kernel prep (copy, normalise, alias) 1100, VFS gates 410, `open_direct` 1330 (walk + `open_finish_v` + OFile alloc +
files lock), description alloc 220, fd install 280, set_mnt 175; close: table 330, reference drop 140, `ofd::put` 320, lock tables
160, `close_direct` 660. f2fs t1 `open_direct` ~2600 (f2fs `open_slot` + `since` map); f2fs t4 `open_direct` 6000-7700
(the f2fs mount lock is shared by 4 threads).

## Result

| row (ns/op) | tmpfs before -> after | f2fs before -> after |
|---|---|---|
| open_close_t1 | 1843 -> 1232 | 2044 -> 1579 |
| open_close_t4 | 4111 -> 3038 (host-noise 2744-4188) | 4095 -> 4116-5604 (noise) |
| stat_hot_t1 | 505 -> 541 (noise 486-569) | 523 -> 533 |

perfab (`scripts/perfab/perfab.sh --groups fs --cases fs_tmpfs`, FSROWS="stat_hot1 open_close1 open_close4", 2 vCPU pinned guests, 3 reps,
median; A = Linux guest, L = LeandrOS, `vfs.fastopen=0` -> `1`):

| row | A (Linux) | L before | L after | score L vs A before -> after |
|---|---|---|---|---|
| tmpfs open_close_t1 | 1276 / 1252 | 1817 | 1262 | 0.70 -> 0.99 |
| tmpfs open_close_t4 | 2870 / 2845 | 4796 | 3720 | 0.60 -> 0.76 |
| tmpfs stat_hot_t1 | 780 / 830 | 514 | 515 | 1.52 -> 1.61 (no regression) |

f2fs rows were not run in perfab (no f2fs/xfs host images on this box: mkfs images need the loop-mount step); f2fs numbers are the in-guest microbench above.
`FSROWS` (new, perfab.sh/perfab-guest.sh) limits the fs group's L rows to a list (the A guest still runs them all).

## Deferred

* f2fs t4: the shared f2fs mount lock in `open_slot`/`release` (4000+ ns), memfs `st` lock in open/release (global per instance).

Done since: the routing memo for open (`vfast.md`, "Open", only with `vfs.fast=1`), and the table of open file descriptions is in 8
shards with a lock each (`servers/vfs/src/ofd.rs`): an open takes its slot from the shard of its CPU, so the four threads of
`open_close_t4` no longer share the `OFDS` lock and the lines of neighbouring slots. It grows by 512 slots in a block of its own, made
with no lock held, instead of moving one array that is above 32 KiB from the second step on. To be measured: perfab
`open_close_t1`, `open_close_t4`.
