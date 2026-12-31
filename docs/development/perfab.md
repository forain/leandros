# perfab: the same benchmark on Linux and on LeandrOS

`scripts/perfab/perfab.sh` boots two QEMU/KVM guests of identical shape on one machine, a Linux one (**A**) and a LeandrOS one (**L**), runs the same static `ec2bench` binary (`scripts/ec2bench/ec2bench.c`) in both with the repetitions interleaved (L, A, L, A, …), and prints a table with median, spread and score. It is the tool for the comparison with Linux; to ask only whether a commit is slower than its base, use `fleet perf` ([workflow](workflow.md#locks-the-regress-farm-and-lane-discipline)). It runs on x86-64 and, written but not yet run there, on an arm64 machine with KVM. The numbers it produced are in the [performance notes](perf/README.md).

## Run

```bash
./scripts/build-all.sh --arch x86_64               # the tree under test (release)
scripts/perfab/perfab.sh all                       # prepare, up, run (5 reps), report, down
scripts/perfab/perfab.sh --reps 7 --groups "micro net" all

# step by step; one row or a few rows
scripts/perfab/perfab.sh prepare                   # build ec2bench (zig cc, musl), fetch Alpine, build the initramfs
scripts/perfab/perfab.sh up                        # boot A and L, pin, push the binary; writes $PERFAB_DIR/runs/<stamp>/
scripts/perfab/perfab.sh --reps 5 --cases "clock syscall" run
scripts/perfab/perfab.sh report                    # table, also saved as runs/<stamp>/report.md
scripts/perfab/perfab.sh down
```

A full run of five repetitions takes about 20 minutes. The run directory holds `raw.jsonl` (every sample), `meta.txt` (the guests' `uname`, clocksource and devices), `guest-*.log`, the serial logs and `load.log`.

**Reading the table.** `score` is L/A for throughput and A/L for latency and time, so **below 1.00 means LeandrOS is behind Linux**; rows are sorted worst first. The `EC2 score` column is the same row of the t3a.micro table in [aws-ec2.md](../hardware/aws-ec2.md); `**!**` marks a row where the two differ by more than 3x.

| Option or variable | Effect |
|---|---|
| `--reps N` | Repetitions (5) |
| `--groups "…"` | Row groups, [below](#groups-and-rows) (default `micro net blk`) |
| `--cases "…"` | Single rows by name |
| `--run DIR` | Use an existing run directory again |
| `--no-a`, `--no-l` | Boot only one guest, to test two builds against the same Linux numbers |
| `PERFAB_DIR` | Work directory (default `/data/perfab`); must be on a real disk, never tmpfs |
| `PERFAB_REPO` | The checkout whose images L boots |
| `PERFAB_L_CMDLINE`, `PERFAB_A_CMDLINE` | Extra kernel command-line words |
| `PERFAB_VCPUS`, `PERFAB_MEM`, `PERFAB_DISK_GIB` | Guest shape (2, 4G, 4) |
| `PERFAB_CPUS="a0 a1 aaux l0 l1 laux"` | Override the choice of host cores |
| `NETSECS`, `DISKSECS`, `MICROSECS`, `FSSECS` | Seconds per timed row (5, 5, 1, 2) |
| `STATS=1` | Per row, a `STAT` line with `/proc/stat` and the lock statistics before and after |
| `PERFAB_QUIET=0`, `PERFAB_MACHINE`, `PERFAB_DRAIN_MAX` | The quiet-host hold, [below](#quiet-host) |

## The two guests

- **A, Linux:** the Alpine edge `linux-virt` kernel (version in `$PERFAB_DIR/dl/versions.txt`) with a small initramfs: busybox-static as init, the NVMe and virtio-net modules, `ec2bench` and `perfab-guest.sh`. The host starts a repetition through a busybox `nc` listener on a forwarded port. `prepare` downloads the two packages once.
- **L, LeandrOS:** the image of the checkout, copied by reflink into the run directory, with `nvme.rw=1` added to its command line. Repetitions run over ssh as root with the `~/.ssh/leandros_remote` key.
- **Same shape:** q35 with KVM, `-cpu host`, 2 vCPUs, 4 GiB, one NVMe controller backed by a 4 GiB raw file (`cache=none,aio=native`), one user-mode virtio-net, virtio-rng. L also has its system disks.
- **Pinning:** `perfab-host.py pick` samples `/proc/stat` and takes the six least busy physical cores inside one L3 domain; each guest gets two cores for its vCPU threads and one for QEMU's other threads ([cross-L3 effects](perf/xl3.md)). Per repetition the harness appends the load average, the number of QEMU processes and the busy share of the pinned cores to `load.log`: read it before believing a number.
- **Clock:** when the host's clocksource is `hpet`, KVM's kvm-clock is not marked stable and a Linux guest has no vDSO fast path (`clock_gettime` about 370 ns instead of 17 ns). A therefore boots with `clocksource=tsc tsc=reliable`. Do not drop it: it would make LeandrOS look better than it is.

## Quiet host

`run`, `all` and `up` ask FleetCI for the machine through [`scripts/perfab/fleet-hold.sh`](../../scripts/perfab/fleet-hold.sh). It drains the machine, so nothing new is placed on it, waits for the running tasks (up to `PERFAB_DRAIN_MAX`, 3600 s, then exit 75), runs the benchmark and puts the machine back to work. If the script is killed, a background process stops the benchmark and undrains. The drain's reason carries an id of the hold, so a drain made by a person stays. After a restart in the middle of a run the machine stays drained until the next run, which recognises its old hold; `fleet undrain` by hand does it at once.

The machine's name comes from the worker's configuration (`PERFAB_MACHINE` overrides). On a machine that is no FleetCI worker nothing is held. `PERFAB_QUIET=0` turns the hold off; a timing run on a busy host is not a measurement. The hold ends with each command: use `all`, or `fleet-hold.sh <who> <command>` around `up`, `run` and `down`.

## Groups and rows

| Group | Rows |
|---|---|
| `micro` | `syscall`, `ctxsw`, `futex`, `fork` (fork and fork+exec), `mmap`, `mmapmt` (N threads of mmap 64k, touch, munmap), `clock`, `fault`, `sleepjitter`, `memcpy`, `stream1`, `stream2` |
| `net` | Loopback inside the guest: `lo_tcp`, `lo_udprr`, `lo_tcprr`, `udp_lo_tx`, `udp_lo_rx` |
| `blk` | `blk_nvme`: the NVMe scratch disk, 4k random read and write at 1 and 16 jobs, 128k sequential |
| `vnet` | `vnet_tcp`, `vnet_udprr`, `vnet_tcprr`: from the guest over virtio-net to `ec2bench` servers on the host (10.0.2.2). QEMU's user network is part of every row, so compare A with L only |
| `fs` | The file-system rows on f2fs, xfs and tmpfs, [below](#file-system-rows) |
| `fuse` | The hot read rows and the write and copy rows through `scripts/perfab/passfs`, a small Rust FUSE server that hands every request on to a tmpfs directory. The same static binary runs in both guests |
| `fsc` | `copy_rw`, `copy_file_range` and `reflink_64m` on the xfs image mounted writable (L gets `xfs.rw=1 xfs.rw_data=1`). LeandrOS shares blocks on xfs only with `PERFAB_L_CMDLINE=xfs.rw_reflink=1`; without it `reflink_64m` has no score |
| `fsx` | The write rows on the same writable xfs image: `create_unlink_t1/t4`, `write_fsync_4k`, `write_fsync_4k_t4`, appends, overwrites of 4 and 64 KiB, `dwrite_128k_t1`, `untar_sim` |
| `fsw` | `pwrite_4k`, `fstat_hot`, `open_close_t1`, `stat_hot_t1` on an overlay mount and the xfs image; with `--no-a` and `PERFAB_L_CMDLINE="serve.fastw=0"` against the default it compares the writable fast path with the message path |

### File-system rows

`--groups fs` runs on both guests against the same images made by Linux: `mkfs.f2fs` and `mkfs.xfs` images of 2 GiB, filled on the host through a loop mount by `ec2bench fsmkdata` (a file at depth 4, 2000 small files, a directory of 10,000 entries, a 256 MiB and a 64 MiB file, a copy of the static binary), built once into `$PERFAB_DIR/fs-*.img` and attached to both guests as two more NVMe controllers. tmpfs is filled inside the guest. `$PERFAB_DIR` needs about 6 GiB more, and the host needs `sudo` for the loop mounts.

| Row | Measures |
|---|---|
| `stat_hot_t1/t4`, `stat_missing`, `open_close_t1/t4` | Path walk at depth 4, with 1 and 4 threads |
| `stat_cold` | 2000 distinct files after a cache drop |
| `getdents_10k` | Cold and hot, ns per entry |
| `seqread_cached/cold`, `randread_4k_cached/cold` | 128 KiB sequential and 4 KiB random reads |
| `mmap_fault_cached/cold` | ns per 4 KiB page of a 64 MiB private file mapping |
| `exec_small` | fork and exec of the static binary on that file system |
| `create_unlink_t1/t4`, `write_fsync_4k` | On the writable file systems (f2fs, tmpfs) |
| `write_fsync_4k_t4`, `dwrite_128k_t1/t4`, `dwrite_1m_t1` | Four threads that write and fsync a file each; `O_DIRECT` overwrites of blocks already on the disk (`PERFAB_L_CMDLINE=f2fs.diozc=1` sends them without a copy on f2fs) |
| `untar_sim`, `untar_tar` | 2000 files in 100 directories created, written and removed; the same static busybox extracting `kernel/` and `servers/` of the checkout (`$PERFAB_DIR/src.tar` is kept; delete it for a new one) |
| `copy_rw`, `copy_file_range` | 64 MiB with the final fsync |
| `dropcheck` | The proof row for cold rows: passes when the re-read after the drop read at least 90 % of 64 MiB from the device |

The report names the rows `fs_<fs>/<row>`. xfs is read-only on LeandrOS unless the command line says otherwise, so the `fs` group has only its read rows.

Every cold row writes 3 to `/proc/sys/vm/drop_caches` first and emits `sectors`: the read-sector delta of `/proc/diskstats` around the timed part. A cold row with `sectors` 0 means the drop did not reach a cache, not that the file system is fast. More sectors with fewer, larger requests is readahead.

The host loop mounts use an explicit type and a loop device of their own (`losetup -f --show`, `mount -t f2fs|xfs`, `losetup -d`). A device leaked by a killed run shows in `losetup -a` as `… (deleted)`; detach only those, never `losetup -D`.

### drop_caches

`echo N > /proc/sys/vm/drop_caches` needs `CAP_SYS_ADMIN` in the initial user namespace and does not sync, as on Linux, so the harness syncs first. The write runs the registered shrinkers ([shrinkers](../kernel/memory.md#shrinkers-and-drop_caches)):

| N | Drops |
|---|---|
| 1 | The `pagecache` shrinker: clean, unmapped pages |
| 2 | `serve_names` (the dentry, inode and walk caches of every fscore mount; open descriptors untouched), `fs_meta` (block caches of the Serve file systems, such as xfs) and `f2fs_cache` (the clean slots of every f2fs mount's block cache) |
| 3 | Both. Level 1 alone does not make a read cold, because names and metadata stay |

`/proc/leandros_shrink` has one line per shrinker (`name order calls objs freed_pages kept last_level last_ns`), and `/proc/vmstat` has `drop_pagecache`, `drop_slab` and `pgpgin`. The in-guest test is `/bin/droptest` (suite `droptest`).

The writable file systems (f2fs, tmpfs) and FUSE also have the row `rename_t1`: one rename of a file within a directory,
there and back.

## aarch64

On an arm64 machine with KVM (a Pi 5 that runs Linux) the harness takes aarch64 guests by itself: `virt` with the host's GIC, the aarch64 Alpine kernel, UEFI firmware from the places `driver.py` knows. Four cores are too few for two guests, so both are pinned to the same three; the repetitions take turns and the waiting guest is idle. `PERFAB_MEM=2G` leaves an 8 GB board some room. A machine without zig, cargo and `mkfs.xfs` gets its work directory from another one:

```bash
PERFAB_ARCH=aarch64 PERFAB_DIR=<folder> scripts/perfab/perfab.sh prepare     # on the PC; also scripts/build-all.sh --arch aarch64
rsync -a <folder>/ <pi>:<folder>/                                             # and the checkout with its images
PERFAB_DIR=<folder> scripts/perfab/perfab.sh --groups "micro net blk fuse" all   # on the Pi
```

The groups `fs`, `fsc` and `fsx` also need `fs-f2fs.img` and `fs-xfs-np.img` in the folder; they are made at the first `up` on a machine with `mkfs.f2fs`, `mkfs.xfs` and sudo. They are the same for every architecture except for the program in `bin/nop`, so make them on the Pi for the `exec` row. This mode has not been run on a Pi yet.

## Helpers

- `scripts/perfab/kvmexits.sh <qemu-pid> <secs> [vector…]` is the host's view of one guest while a workload runs: VM exits by reason (`perf kvm stat`) and the delay between an interrupt being accepted and injected. It needs root for tracepoints.
- `ec2bench speed DIR` prints the file-system rows as `BENCH` lines for `fleet perf`; suite `fsspeed` runs it on `/tmp` and `/home`.

## What it does not cover

- AArch64 under TCG: the numbers need KVM on an arm64 host.
- Throughput from the guest to the outside: QEMU's user-mode network measures slirp.
- Absolute disk numbers: they include the host's NVMe and the file below the emulated controller, the same for both guests. Compare L with A, not with the EC2 numbers.
