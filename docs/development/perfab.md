# perfab: local A/B performance harness (Linux vs LeandrOS)

`scripts/perfab/perfab.sh` boots two QEMU/KVM guests of identical shape on the development machine, runs the
SAME static `ec2bench` binary (`scripts/ec2bench/ec2bench.c`, the benchmark of the EC2 baseline in
`docs/hardware/aws-ec2.md`) in both, with the repetitions interleaved (L, A, L, A, ...), and prints a table
with median, IQR and score. No cloud, no cost. Every perf lane uses it for its before/after numbers.

* **A** = Linux: the Alpine edge `linux-virt` kernel (version in `$PERFAB_DIR/dl/versions.txt`) with a tiny
  initramfs: busybox-static as init, the NVMe/virtio-net modules, `ec2bench` and `perfab-guest.sh`. A busybox
  `nc -e sh` listener on guest port 7000 (host-forwarded) is how the host starts a repetition. No rootfs, no
  package manager; `prepare` downloads the two apks from the Alpine mirror once. Cmdline:
  `console=ttyS0 clocksource=tsc tsc=reliable` (see "Clock" below).
* **L** = LeandrOS: the x86_64 image of the checkout (`leandros-limine-x86_64.img` + `f2fs-data0/1`, built by
  `./scripts/build-all.sh --arch x86_64`), copied (reflink) into the run directory, its limine cmdline
  extended with `nvme.rw=1` (NVMe is read-only by default). Repetitions run over ssh as root with the
  `~/.ssh/leandros_remote` key (the key the image already imports).
* **Same shape**: q35 + KVM, `-cpu host`, 2 vCPUs (1 socket, 2 cores), 4 GiB, one NVMe controller backed by a
  4 GiB raw file in `$PERFAB_DIR` (default `/data/perfab`, XFS on a real disk; the harness refuses `/tmp`),
  `cache=none,aio=native`, one virtio-net (user mode), virtio-rng. L additionally has its three virtio-blk
  system disks.
* **Pinning**: `perfab-host.py pick` samples `/proc/stat` and takes the six least busy physical cores (the
  SMT sibling counts); each guest gets two cores for its two vCPU threads (1:1) and one for QEMU's other
  threads. `PERFAB_CPUS="a0 a1 aux l0 l1 aux"` overrides. Per repetition the harness appends the load
  average, the number of QEMU processes and the busy percentage of the pinned cores and their SMT siblings to
  `load.log`: other lanes and the farm run on the same machine, so read it before believing a number.

## Run

```bash
./scripts/build-all.sh --arch x86_64               # the tree under test (release)
scripts/perfab/perfab.sh all                       # prepare, up, run (5 reps), report, down
scripts/perfab/perfab.sh --reps 7 --groups "micro net" all

# step by step; one row or a few rows
scripts/perfab/perfab.sh prepare                   # build ec2bench (zig cc, musl), fetch Alpine, build initramfs
scripts/perfab/perfab.sh up                        # boot A and L, pin, push the binary; writes $PERFAB_DIR/runs/<stamp>/
scripts/perfab/perfab.sh --reps 5 --cases "clock syscall" run
scripts/perfab/perfab.sh report                    # table, also saved as runs/<stamp>/report.md
scripts/perfab/perfab.sh down
```

* `--groups`: `micro` (syscall, ctxsw, futex, fork/exec, mmap, mmapmt (N threads x mmap 64k+touch+munmap), clock, fault, sleepjitter, memcpy, stream),
  `net` (loopback tcp/udp/rr, udp tx/rx), `blk` (the NVMe scratch disk: 4k rand r/w at 1 and 16 jobs, 128k
  seq), `vnet` (tcp/udp-rr/tcp-rr from the guest over virtio-net to `ec2bench` servers on the host's loopback, which QEMU's user
  network shows the guest as 10.0.2.2; QEMU's own network stack is part of every row, the same for both guests, so compare A with
  L and do not read the numbers as the driver's limit). `--cases` takes case names: `syscall ctxsw futex fork mmap mmapmt clock fault sleepjitter memcpy stream1
  stream2 lo_tcp lo_udprr lo_tcprr udp_lo_tx udp_lo_rx vnet_tcp vnet_udprr vnet_tcprr blk_nvme`.
* Test two builds against the same Linux: boot only one side with `--no-a` / `--no-l`, or use
  `PERFAB_REPO=<other checkout>` for L. Extra kernel words: `PERFAB_L_CMDLINE="nvme.msix=1"`,
  `PERFAB_A_CMDLINE=...`. Seconds per timed case: `NETSECS DISKSECS MICROSECS` (5 5 1).
* A full 5-repetition run takes about 20 minutes. `$RUN/raw.jsonl` has every sample, `meta.txt` the guests'
  `uname`, clocksource and devices, `guest-*.log` the guests' stderr, `L-serial.log` / `A-serial.log` the
  consoles.
* Output table: `score` is L/A for throughput and A/L for latency and time, so **below 1.00 means LeandrOS
  is behind Linux**; rows are sorted worst first. The `EC2 score` column is the same row in the
  t3a.micro table of `docs/hardware/aws-ec2.md`; `**!**` marks a row where the local and EC2 scores differ by
  more than 3x.

## Quiet host

`run` and `all` (and `up` and `knobcheck.sh`) ask FleetCI for the machine through
[`scripts/perfab/fleet-hold.sh`](../../scripts/perfab/fleet-hold.sh): it drains the machine, so nothing new is placed on it, waits for the
running tasks (up to `PERFAB_DRAIN_MAX`, 3600 s, then exit 75), runs the benchmark and puts the machine back to work. If the script itself is
killed, a background process stops the benchmark and does that. The drain's reason carries an id of the hold, so a drain made by a person stays. After a restart in the middle of a run the machine stays drained until the next run, which recognises the old hold (its id names machine and user) and takes it back; `fleet undrain` by hand does it at once. The machine's name comes from the worker's configuration; `PERFAB_MACHINE=<name>` overrides it. On a machine that is no FleetCI worker
nothing is held. `PERFAB_QUIET=0` turns it off (a timing run on a busy host is not a measurement). The hold ends with each command: use `all`, or
`fleet-hold.sh <who> <command>` around `up`, `run` and `down`.

To ask only whether a commit is slower than its base, `fleet perf --arch <arch> <base> <commit> -- <guest command>` does everything itself; perfab is
for the comparison with Linux.

## File-system group (`--groups fs`, lane fsperf)

`scripts/perfab/perfab.sh --groups fs [--reps N] run` runs the file-system rows on both guests against the SAME
Linux-mkfs'd images: `mkfs.f2fs` and `mkfs.xfs` (the real /data feature set without parent pointers) images of 2 GiB, populated on the
host through a loop mount by `ec2bench fsmkdata` (a depth-4 file, 2000 small files, a 10,000-entry directory,
a 256 MiB and a 64 MiB file, a copy of the static binary to exec), built once into `$PERFAB_DIR/fs-*.img` and
attached to both guests as two extra NVMe controllers (copies per guest). tmpfs is populated inside the guest.
`$PERFAB_DIR` needs about 6 GiB more; the sudo is only for the loop mounts on the host.

Rows (`ec2bench fs CASE DIR SECS`; `FSSECS` sets the 2 s of each timed row): `stat_hot_t1/t4` (depth 4),
`stat_missing`, `open_close_t1/t4`, `stat_cold` (2000 distinct files after drop_caches), `getdents_10k` (cold
and hot, ns per entry), `seqread_cached/cold` (128 KiB reads), `randread_4k_cached/cold`, `mmap_fault_cached/cold`
(ns per 4 KiB page of a 64 MiB private file mapping), `exec_small` (fork + exec of the static binary on that
file system), and on the writable file systems (f2fs, tmpfs) `create_unlink_t1/t4`, `write_fsync_4k`,
`untar_sim` (2000 files of 200 B - 14 KiB in 100 directories, create/write/utimens, then rm; a synthetic
source-tree extraction), `untar_tar` (the same static busybox extracts the same archive on both systems, `kernel/` and `servers/`
of the checkout, then `rm -r`; `$PERFAB_DIR/src.tar` is made once and kept, delete it for a new one), `copy_rw` and `copy_file_range` (64 MiB, with the final fsync).
xfs is read-only on LeandrOS unless the command line says otherwise, so this group only has its read rows.
FUSE and copies on xfs are groups of their own:

* `--groups fuse`: `scripts/perfab/passfs`, a small Rust FUSE server that hands every request on to a directory, runs as the same static
  binary in both guests over a tmpfs. The rows `fs_fuse/...` are the hot read rows and the write and copy rows, so their time is the kernel's
  side of FUSE plus the same server. `prepare` builds it with cargo for `<arch>-unknown-linux-musl`.
* `--groups fsc`: `copy_rw`, `copy_file_range` and `reflink_64m` (FICLONE of a 64 MiB file and an fsync, ns per clone) on the xfs image,
  mounted writable. The harness gives LeandrOS `xfs.rw=1 xfs.rw_data=1` and the image's fixed UUID. LeandrOS shares
  blocks on xfs only with `PERFAB_L_CMDLINE=xfs.rw_reflink=1`; without it its side of `reflink_64m` is an errno and that row has no score.

Cold rows write 3 to `/proc/sys/vm/drop_caches` first (see below); `dropcheck` is the proof row (`pass` = 1
when the drop emptied `Cached:` and the re-read went back to the device).
The report names the rows `fs_<fs>/<row>`; xfs rows `exec_small`/`mmap_*` on LeandrOS carry an errno until
lane 4 (`fileio`) wires mmap/exec for xfs.

### Image prep and mount robustness (lane perfabfix)

* The host loop mounts in `do_fsimg` use an explicit type and our own loop device
  (`losetup -f --show`, `mount -t f2fs|xfs`, always `losetup -d` afterwards). `mount -o loop` autodetect could
  fail on a freshly mkfs'd xfs image ("wrong fs type": the f2fs superblock probe ran against the xfs image), and
  the failed mount left the loop device attached to a file that was then deleted with its lane directory.
  Leaked devices show up as `losetup -a` entries `/data/perfab-*/... (deleted)`; unmount and `losetup -d` only
  those, never `losetup -D`.
* `fsmount` in `perfab-guest.sh` retries the whole NVMe scan 5 times (2 s apart) and logs the device list on a
  failed try, so a namespace that is still enumerating or a failed size probe no longer ends in
  "f2fs mount failed, f2fs rows skipped".

### drop_caches

`echo N > /proc/sys/vm/drop_caches` (CAP_SYS_ADMIN in the initial user namespace; no sync, as on Linux, so the
harness syncs first): the write calls `mm::shrink::shrink_all(N & 3, DropCaches, usize::MAX)`, which runs the registered
shrinkers top-down (design: docs/design/colddrop.md). 1 = the `pagecache` shrinker (clean, unmapped pages; dirty,
FILLING and mapped pages stay). 2 = `serve_names` (order 0: the dentry/inode/walk-memo caches of every fscore mount,
open fds untouched), then `fs_meta` (order 2: `drop_block_caches_counted` of the Serve filesystems, e.g. xfs tags and
extent runs) and `f2fs_cache` (order 2: the clean slots of every f2fs mount's block cache, synchronous, under the
mount lock). 3 = both. Level 1 alone does not make a read cold: names and metadata stay, so ec2bench drops with 3. `/proc/leandros_shrink` has one line per shrinker
(`name order calls objs freed_pages kept last_level last_ns`, header = drop counters and runs for want of memory), `/proc/vmstat` has
`drop_pagecache`, `drop_slab`, `pgpgin`. The in-guest test is `/bin/droptest` (suite `droptest`).

### Cold rows and `sectors`

Every cold row (`stat_cold`, `getdents_10k`, `seqread_cold`, `randread_4k_cold`, `mmap_fault_cold`) now emits `sectors`:
the /proc/diskstats read-sector delta (nvme whole disks, 512 B units) around the timed part only, for L and A alike.
`dropcheck` passes on sectors only (`sectors_cold` >= 90% of 64 MiB). A cold row with `sectors` 0 means the drop did
not reach a cache, not that the filesystem is fast. Compare L/A `sectors` per row: more sectors with fewer, larger I/Os
is readahead, ~0 is a bug. Since lane colddrop blkdev `raw_read`, `raw_read_batch` and `raw_write` are accounted too (xfs
reads through `raw_read`).

## aarch64

On an arm64 machine with KVM (a Pi 5 that runs Linux) the harness takes aarch64 guests by itself: `virt` with the host's GIC, the aarch64 Alpine
kernel, UEFI firmware from the places `driver.py` knows. Four cores are too few for two guests, so both are pinned to the same three (two vCPUs
and one for QEMU's other threads); the repetitions take turns and the waiting guest is idle. `PERFAB_MEM=2G` leaves an 8 GB board some room.
A machine without zig, cargo and mkfs.xfs gets its working folder from another one:

```bash
PERFAB_ARCH=aarch64 PERFAB_DIR=<folder> scripts/perfab/perfab.sh prepare     # on the PC; also build the images: scripts/build-all.sh --arch aarch64
rsync -a <folder>/ <pi>:<folder>/                                             # and the checkout with its images, first
PERFAB_DIR=<folder> scripts/perfab/perfab.sh --groups "micro net blk fuse" all   # on the Pi
```

The groups `fs` and `fsc` also need the two images `fs-f2fs.img` and `fs-xfs-np.img` in the folder; they are made at the first `up` on a machine
with `mkfs.f2fs`, `mkfs.xfs` and sudo, and are the same for every architecture but for the program in `bin/nop`, so make them on the Pi for the `exec` row.
The aarch64 mode was written without a run on a Pi.

## Clock

The host's clocksource may be `hpet` (check `/sys/devices/system/clocksource/clocksource0/current_clocksource`);
then KVM's kvm-clock is not marked stable and a Linux guest on kvm-clock has no vDSO fast path
(`clock_gettime` ~370 ns). A therefore boots with `clocksource=tsc tsc=reliable`, which is what AL2023 used on
EC2 (vDSO, ~17 ns here). Do not drop it: it would make LeandrOS look better than it is.

## What it does not cover

* aarch64 off a Pi 5: the numbers need KVM on an arm64 host, never TCG (see below).
* Guest-to-host virtio-net throughput: QEMU's user-mode network measures slirp, not the guest. The network
  rows are loopback inside the guest, as in the EC2 baseline.
* Disk numbers include the host's NVMe and the XFS file below the emulated controller, identical for both
  guests; compare L with A, not with the EC2 numbers.

## Serve write/fstat group (`--groups fsw`, lane servefastw)

`perfab.sh --no-a --groups fsw` runs `pwrite_4k`, `fstat_hot`, `open_close_t1` and `stat_hot_t1` on an overlay mount (tmpfs-backed layers)
and the xfs image (read-only). Use `PERFAB_L_CMDLINE="serve.fastw=0"` against `=1` (the default) for a same-binary A/B of the writable
`ServeFast` path (`Serve::pwrite_fid` / `fstat_fid`): overlay pwrite 4k 0.54x and fstat 0.71x of the message path (median of 9 pairs).
