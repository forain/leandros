# Performance notes

These pages say how the speed of LeandrOS is measured, what the last measurements were, and which paths are known to be slow and why. All numbers come from x86_64 KVM guests on one development machine; nothing here was measured on real hardware or on aarch64.

| Page | What it holds |
|---|---|
| [File-system baseline](fs-baseline.md) | The latest number for every file-system row, the Linux reference, and the known slow spots |
| [Fast stat and open paths](vfast.md) | The typed `stat` and `open` paths, the routing memo behind `vfs.fast=`, and how to verify it |
| [Process start](forkexec.md) | Cost of `fork`, `vfork`, `posix_spawn` and `exec`, and the scripts that measure them |
| [Mapped-file faults](mmapfault.md) | Cost of a page fault on a cached file page, the stage counters, and the fault-around window |
| [Cross-L3 effects](xl3.md) | Why a guest whose vCPUs sit on two L3 caches is two to three times slower on 4-thread rows |

## Tools

| Tool | Use it for | Where |
|---|---|---|
| `scripts/perfab/perfab.sh` | The comparison with Linux: two guests of the same shape run the same `ec2bench` binary in turn | [perfab](../perfab.md) |
| `fleet perf --arch <arch> <base> <commit> -- <guest command>` | Whether a commit is slower than its base | [perfab](../perfab.md#quiet-host) |
| `/bin/ec2bench speed DIR [case...]` | The file-system rows as `BENCH <fs>_<case>_ns=<n>` lines for `fleet perf`; the suite `fsspeed` runs it on `/tmp` and `/home` | `ec2bench speed --help` |
| `/bin/ec2bench fs ROW DIR SECS` | One file-system row by hand in a running guest (write rows need `EC2BENCH_ALLOW_WRITE=1`) | [`ec2bench.c`](../../../scripts/ec2bench/ec2bench.c) |
| `scripts/forkexec/` | Process start, case by case | [Process start](forkexec.md) |
| `/bin/wakelat` | Wake-up latency through a pipe (rows `pipe`, `pipe_pinned`, `pipe_rtt_proc`); suite `wakelat` | `userland/wakelat` |
| `/bin/mmapbench file [rounds]` | Mapped faults and cached reads of a file on the root (`f_*`) and a memfd (`m_*`) as `BENCH` lines for `fleet perf` | [mmapfault](mmapfault.md) |
| `/bin/memfdbench` | Map and first-touch cost of memory files (rows `memfd_map`, `memfd_rfault`, `memfd_fault`, `memfd_shm`) | `userland/memfdbench` |
| `scripts/lockprof/` | Lock and fault profile of a parallel build | [`README`](../../../scripts/lockprof/README.md) |
| `pcsample`, `pcprof` | Profile of user code in the guest (it does not see kernel time) | [profiling](../profiling.md) |

## Rules for a number that counts

- **Quiet host.** `perfab.sh` drains the machine in FleetCI before it runs (see [perfab](../perfab.md#quiet-host)). On a host with a load average of 5 to 10 the spread of a cell is 10 to 20%, and rows that sync to disk move by a factor of four (f2fs `write_fsync_4k`: 2.3 ms quiet, 9 ms loaded). `load.log` in the run directory records the load of every repetition.
- **One L3 cache for a guest.** `perfab-host.py pick` places each guest inside one L3 domain. When you pin by hand with `PERFAB_CPUS`, do the same, or the 4-thread rows are two to three times slower ([Cross-L3 effects](xl3.md)).
- **Interleave and repeat.** Take five repetitions, alternate the two sides, boot fresh for each variant, and report the median. Within one boot a row repeats within 2%; between boots it does not.
- **Same binary, one switch.** Where a kernel option exists for the change (table below), compare the two values with `PERFAB_L_CMDLINE=...` and `--no-a` instead of two builds.
- **Name the date.** Every number on these pages carries the date of its measurement. Take a new one before you quote it for another purpose.
- A row needs work when it is slower than Linux on the same machine by more than the spread of its five runs.

A subset of the file-system rows runs with `FSROWS`, for example `FSROWS="stat_hot1 open_close1 open_close4" scripts/perfab/perfab.sh --no-a --groups fs --reps 5 all`. With `FSROWS` set the create, write and copy rows are skipped. The row names that `ec2bench fs` accepts are: `stat_hot1 stat_hot4 stat_missing open_enoent1 access_missing open_close1 open_close4 create_unlink1 create_unlink4 stat_cold dropcheck getdents seqread_cached seqread_cold randread_cached randread_cold write_fsync bigappend pwrite4k overwrite256 overwrite4k overwrite4k4 overwrite64k fstat_hot mmap_cached mmap_cold mmap_sparse mmap_sparse1m exec untar untar_tar copy copy_cfr reflink`.

## Where the time goes

### Counters in the guest

| Source | What it shows |
|---|---|
| `sched.prof=1` and `/proc/lockstat` | Off by default. Adds `prof_stage NAME calls total_ns pages` (stages of the file fault and read paths, see [Mapped-file faults](mmapfault.md#stage-counters)), `prof_stamp` (time between named points of `fork` and `exec`, see [Process start](forkexec.md)) and `prof_mmlock` (contention of the memory locks). Read the file before and after a workload and subtract. |
| `/proc/lockstat`, line `vfast` | Hits, misses and mismatches of the routing memo ([Fast stat and open paths](vfast.md#switches-and-counters)) |
| `/proc/rqhold` | Holds of the run-queue lock for each operation; the `# percpu` line has `fsctx_miss` |
| `[fslock] F2FS_MOUNTS ...` on the console | Summary lines for 5 s windows: acquisitions of the f2fs mount lock, how many waited, and hold times |
| `STATS=1` with `perfab.sh` | `ec2bench` writes `{"ls":...}` lines to `raw.jsonl` that bracket only the timed loop of a row, so the counters of a row can be subtracted without the setup |

### Profile of the guest kernel from the host

`pcsample` cannot see kernel time. This profile can; run it on the host while the row runs in the guest:

```bash
nm -n target/final-x86_64/kernel | grep -i ' [tdbr] ' > /tmp/guest.syms
perf kvm --guest --guestkallsyms=/tmp/guest.syms --guestmodules=/dev/null \
    record -e cycles:HG -c 200000 -C <host cpus of the vCPUs> -- sleep 5
perf kvm --guest --guestkallsyms=/tmp/guest.syms --guestmodules=/dev/null report --stdio --sort sym
```

Only the event `cycles:HG` through `perf kvm --guest` works. Plain `cycles:G` and AMD IBS give host addresses or samples that slid past the VM exit. Fold the hashed Rust symbols to their last path components before you add them up.

## Switches for a comparison

Each of these is a word on the kernel command line. The default is what `main` does.

| Option | Default | Other values |
|---|---|---|
| `sched.prof=` | `0` | `1` turns the profile counters on; off, each hook is one load and a branch |
| `sched.fsctx=` | on | `0` reads root, cwd and credentials under the run-queue lock again |
| `mm.prefarr=` | `1` | `0` keeps page references in the old tree ([Mapped-file faults](mmapfault.md)) |
| `mm.fawin=` | `16` | fault-around window in pages, rounded down to a power of two, 1 to 128 |
| `mm.faalign=` | `0` | `1` aligns the window to a multiple of its size in the file |
| `mm.faadapt=` | `0` | `1` grows the window on sequential faults, not for executable mappings |
| `mm.farun=` | `0` | `1` maps the faulting page and its cached neighbours as one run; a private store to a cached page takes one fault |
| `mm.refaudit=` | `0` | `1` recounts page references at every read of `/proc/lockstat` |
| `mm.mag=` | on | `0` turns the per-CPU slab magazines off |
| `vfs.fastopen=` | `1` | `0` turns the typed `open` off |
| `vfs.fast=` | `0` | `1` uses the routing memo, `2` also checks every hit against the general path |
| `serve.fastw=` | `1` | `0` sends `pwrite` and `fstat` of a served file through the message path |
| `fscore.onecopy=` | `0` | `1` or `2` let an overwrite of a cached page copy once; rows `overwrite256`, `overwrite4k`, `overwrite4k4`, `overwrite64k` |
| `fscore.fs=` | | no effect: the old request paths of xfs, FUSE and f2fs are gone. xfs parses the word and the mount option `fscore=0\|1` and reads neither; f2fs logs it |
| `f2fs.rfdcrc=` | `1` | `0` flushes the device before every `fsync` record, as before 2026-12-13 |

## Measurements still to take

Nobody has measured these on a quiet host yet. The defaults in the table above wait for them.

- **File-system baseline.** No full run against Linux exists since 2026-12-10; the [baseline](fs-baseline.md) is put together from later partial runs.
- **Process start and wake-up** against Linux on a quiet x86_64 machine and a quiet Pi 5: `scripts/perfab/perfab.sh --groups micro --cases "fork forkx futex ctxsw" --reps 5 all`, the table of [Process start](forkexec.md), and `/bin/wakelat` over five boots (aim: a pipe round trip under 20 µs). On x86_64 run the perfab line once with `PERFAB_CPUS` naming two cores of one cache and once with two cores of different caches.
- **`mm.farun` and `mm.faadapt`**: the plan is in [Mapped-file faults](mmapfault.md#deciding-about-mmfarun-and-mmfaadapt).
- **`vfs.fast=1`** and the sharded table of open files: `FSROWS="stat_hot1 open_close1 open_close4"` with `vfs.fast=0` against `1`, after the verify runs named in [Fast stat and open paths](vfast.md#before-the-default-can-be-1).
- **`fscore.onecopy`**: the four `overwrite` rows with `0`, `1` and `2`.
- **f2fs `write_fsync_4k`** since the second flush went away (2026-12-13).
